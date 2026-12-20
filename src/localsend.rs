//! LocalSend compatibility: protocol v2 (https://github.com/localsend/protocol)
//! next to the Tailscale protocol of NIRU Share.
//!
//! - Discovery: UDP multicast on 224.0.0.167:53317 (announcements), answered
//!   with an HTTPS `register` request, plus the HTTP `register` route itself.
//! - Receiving: an HTTPS server on TCP 53317 with a self-signed certificate.
//!   The fingerprint is the uppercase hex SHA-256 of the certificate (DER),
//!   as in LocalSend. Senders that present a client certificate (LocalSend
//!   1.15 and newer do) are identified by its fingerprint, which cannot be
//!   spoofed; only such senders can be remembered as known devices.
//! - Sending: discover, `prepare-upload`, `upload`, `cancel`, pinned to the
//!   receiver's announced certificate fingerprint.
//!
//! The service runs inside `nirushare serve` only while `enabled = true` in
//! `~/.config/nirushare/localsend.toml`, and steps aside while the LocalSend
//! app itself is running (it needs the same port).

use super::{
    config_dir, data_dir, downloads_dir, ensure_dirs, incoming_notice, now_id, now_secs,
    private_dir, private_file, read_clipboard, runtime_dir, state_dir, url_encode, InboxItem,
};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::Digest;
use sha2::Sha256;
use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4, TcpListener, TcpStream, UdpSocket};
use std::os::unix::net::UnixDatagram;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

pub(crate) const PORT: u16 = 53317;
/// The service port; test builds may move it (NIRUSHARE_TEST_LOCALSEND_PORT).
fn port() -> u16 {
    #[cfg(feature = "test-transport")]
    if let Some(p) = std::env::var("NIRUSHARE_TEST_LOCALSEND_PORT")
        .ok()
        .and_then(|p| p.parse().ok())
    {
        return p;
    }
    PORT
}
const GROUP: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 167);
const PROTOCOL_VERSION: &str = "2.1";
const DEVICE_MODEL: &str = "NIRUX";
/// Connections handled at once; more are closed right away.
const MAX_CONNECTIONS: usize = 16;
/// A request head larger than this is refused.
const HEAD_LIMIT: usize = 16 * 1024;
/// JSON bodies (register, prepare-upload with text previews).
const JSON_LIMIT: usize = 2 * 1024 * 1024;
/// A text message (a `text/plain` file with a preview) up to this size is
/// stored in the inbox as text.
const MESSAGE_LIMIT: usize = 1024 * 1024;
const MAX_FILES: usize = 10_000;
/// Idle socket timeout while reading or writing.
const IO_TIMEOUT: Duration = Duration::from_secs(30);
/// How long the sender's request waits for Accept or Decline.
const ASK_TIMEOUT: Duration = Duration::from_secs(120);
/// An upload session without activity for this long is closed.
const SESSION_IDLE_SECS: u64 = 10 * 60;
/// Non-upload requests allowed per address in RATE_WINDOW.
const RATE_LIMIT: u32 = 60;
const RATE_WINDOW_SECS: u64 = 10;
/// Wrong PINs per address before it is blocked for PIN_BLOCK_SECS.
const PIN_ATTEMPTS: u32 = 3;
const PIN_BLOCK_SECS: u64 = 10 * 60;
/// Free space kept on the disk when receiving.
const KEEP_FREE_BYTES: u64 = 512 * 1024 * 1024;
/// Discovered devices older than this are not shown.
const DEVICE_FRESH_SECS: u64 = 30 * 60;

// ── Settings ──────────────────────────────────────────────────────────────

/// `~/.config/nirushare/localsend.toml`. NIRUSETTINGS edits it too, so it is
/// read leniently and written line by line (comments stay).
#[derive(Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub(crate) struct Settings {
    /// Run the LocalSend service (discoverable, can receive).
    pub enabled: bool,
    /// The name other devices see; empty: the host name.
    pub alias: String,
    /// `known` (known devices go straight in, others are asked about),
    /// `ask` (always ask) or `known-only` (everyone else is declined).
    pub accept: String,
    /// When set, senders must enter this PIN.
    pub pin: String,
    /// Where received files go; empty: the Downloads folder.
    pub folder: String,
    /// Largest transfer in MB; 0: limited only by free disk space.
    pub max_size_mb: u64,
    /// Serve HTTPS (the LocalSend default). `false` serves plain HTTP for
    /// devices with encryption turned off.
    pub https: bool,
}
impl Default for Settings {
    fn default() -> Self {
        Settings {
            enabled: false,
            alias: String::new(),
            accept: "known".into(),
            pin: String::new(),
            folder: String::new(),
            max_size_mb: 0,
            https: true,
        }
    }
}
pub(crate) fn settings_path() -> PathBuf {
    config_dir().join("localsend.toml")
}
pub(crate) fn load_settings() -> Settings {
    load_settings_at(&settings_path())
}
fn load_settings_at(path: &Path) -> Settings {
    fs::read_to_string(path)
        .ok()
        .and_then(|t| toml::from_str::<Settings>(&t).ok())
        .unwrap_or_default()
}
impl Settings {
    fn alias(&self) -> String {
        let alias: String = self
            .alias
            .trim()
            .chars()
            .filter(|c| !c.is_control())
            .take(64)
            .collect();
        if !alias.is_empty() {
            return alias;
        }
        host_name()
    }
    fn accept_mode(&self) -> AcceptMode {
        match self.accept.trim() {
            "known" | "" => AcceptMode::Known,
            "known-only" => AcceptMode::KnownOnly,
            // Unknown values fall back to the safest interactive choice.
            _ => AcceptMode::Ask,
        }
    }
    fn pin(&self) -> Option<String> {
        let pin = self.pin.trim();
        (!pin.is_empty()).then(|| pin.chars().take(32).collect())
    }
    pub(crate) fn folder(&self) -> PathBuf {
        let f = self.folder.trim();
        if f.is_empty() {
            return downloads_dir();
        }
        if let Some(rest) = f.strip_prefix("~/") {
            return super::home().join(rest);
        }
        PathBuf::from(f)
    }
}
#[derive(Clone, Copy, Debug, PartialEq)]
enum AcceptMode {
    Ask,
    Known,
    KnownOnly,
}
fn host_name() -> String {
    let name = fs::read_to_string("/proc/sys/kernel/hostname")
        .or_else(|_| fs::read_to_string("/etc/hostname"))
        .unwrap_or_default();
    let name = name.trim();
    if name.is_empty() {
        "NIRUX".into()
    } else {
        name.chars().take(64).collect()
    }
}

/// Set one `key = value` line in localsend.toml, keeping everything else.
pub(crate) fn set_setting(key: &str, value: &str) -> Result<(), String> {
    ensure_dirs()?;
    set_setting_at(&settings_path(), key, value)
}
fn set_setting_at(path: &Path, key: &str, value: &str) -> Result<(), String> {
    let rendered = match key {
        "enabled" | "https" => match value {
            "true" | "on" | "yes" => "true".to_string(),
            "false" | "off" | "no" => "false".to_string(),
            _ => return Err(format!("{key} takes true or false")),
        },
        "max_size_mb" => value
            .parse::<u64>()
            .map(|n| n.to_string())
            .map_err(|_| "max_size_mb takes a number of MB (0: no limit)".to_string())?,
        "accept" => match value {
            "ask" | "known" | "known-only" => format!("\"{value}\""),
            _ => return Err("accept takes ask, known or known-only".into()),
        },
        "pin" if !value.is_empty() && !value.chars().all(|c| c.is_ascii_alphanumeric()) => {
            return Err("the PIN may only contain letters and digits".into())
        }
        "pin" if value.chars().count() > 32 => return Err("the PIN is too long".into()),
        "alias" | "folder" | "pin" => toml_string(value),
        _ => return Err(format!("unknown setting: {key}")),
    };
    let old = fs::read_to_string(path).unwrap_or_default();
    let mut found = false;
    let mut lines: Vec<String> = old
        .lines()
        .map(|line| {
            let bare = line.trim_start();
            let is_key = bare
                .strip_prefix(key)
                .is_some_and(|rest| rest.trim_start().starts_with('='));
            if is_key && !found {
                found = true;
                format!("{key} = {rendered}")
            } else {
                line.to_string()
            }
        })
        .collect();
    if !found {
        if lines.is_empty() {
            lines.push("# NIRU Share: LocalSend (see `nirushare localsend help`)".into());
        }
        lines.push(format!("{key} = {rendered}"));
    }
    let text = lines.join("\n") + "\n";
    // Must still parse, or nothing is written.
    toml::from_str::<Settings>(&text).map_err(|e| format!("localsend.toml: {e}"))?;
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    fs::write(&tmp, text).map_err(|e| e.to_string())?;
    private_file(&tmp)?;
    fs::rename(&tmp, path).map_err(|e| e.to_string())
}
fn toml_string(value: &str) -> String {
    let mut out = String::from("\"");
    for c in value.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

// ── Identity ──────────────────────────────────────────────────────────────

/// This device's certificate and key, used as server and client identity.
pub(crate) struct Identity {
    pub cert: Vec<u8>,
    pub key: Vec<u8>,
    pub fingerprint: String,
}
pub(crate) fn fingerprint_of(der: &[u8]) -> String {
    hex::encode_upper(Sha256::digest(der))
}
pub(crate) fn identity() -> Result<Identity, String> {
    ensure_dirs()?;
    let cert_path = config_dir().join("localsend-cert.der");
    let key_path = config_dir().join("localsend-key.der");
    if let (Ok(cert), Ok(key)) = (fs::read(&cert_path), fs::read(&key_path)) {
        if !cert.is_empty() && !key.is_empty() {
            let fingerprint = fingerprint_of(&cert);
            return Ok(Identity {
                cert,
                key,
                fingerprint,
            });
        }
    }
    let key = rcgen::KeyPair::generate().map_err(|e| format!("key: {e}"))?;
    let mut params =
        rcgen::CertificateParams::new(Vec::<String>::new()).map_err(|e| format!("cert: {e}"))?;
    params.distinguished_name = rcgen::DistinguishedName::new();
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, "NIRU Share");
    let cert = params.self_signed(&key).map_err(|e| format!("cert: {e}"))?;
    let cert = cert.der().to_vec();
    let key = key.serialize_der();
    for (path, data) in [(&key_path, &key), (&cert_path, &cert)] {
        let tmp = path.with_extension(format!("tmp{}", std::process::id()));
        fs::write(&tmp, data).map_err(|e| e.to_string())?;
        private_file(&tmp)?;
        fs::rename(&tmp, path).map_err(|e| e.to_string())?;
    }
    let fingerprint = fingerprint_of(&cert);
    Ok(Identity {
        cert,
        key,
        fingerprint,
    })
}

// ── TLS ───────────────────────────────────────────────────────────────────

mod tls {
    use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
    use rustls::crypto::{verify_tls12_signature, verify_tls13_signature, CryptoProvider};
    use rustls::pki_types::{
        CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime,
    };
    use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
    use rustls::{CertificateError, DigitallySignedStruct, DistinguishedName, SignatureScheme};
    use std::sync::Arc;

    fn provider() -> Arc<CryptoProvider> {
        Arc::new(rustls::crypto::ring::default_provider())
    }

    /// Accepts the peer certificate only if its fingerprint is the expected
    /// one; LocalSend certificates are self-signed, so there is no chain.
    /// The handshake signature still proves the peer holds the key.
    #[derive(Debug)]
    struct Pinned {
        fingerprint: String,
        provider: Arc<CryptoProvider>,
    }
    impl ServerCertVerifier for Pinned {
        fn verify_server_cert(
            &self,
            end_entity: &CertificateDer<'_>,
            _: &[CertificateDer<'_>],
            _: &ServerName<'_>,
            _: &[u8],
            _: UnixTime,
        ) -> Result<ServerCertVerified, rustls::Error> {
            if super::fingerprint_of(end_entity) == self.fingerprint {
                Ok(ServerCertVerified::assertion())
            } else {
                Err(rustls::Error::InvalidCertificate(
                    CertificateError::ApplicationVerificationFailure,
                ))
            }
        }
        fn verify_tls12_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            verify_tls12_signature(
                message,
                cert,
                dss,
                &self.provider.signature_verification_algorithms,
            )
        }
        fn verify_tls13_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            verify_tls13_signature(
                message,
                cert,
                dss,
                &self.provider.signature_verification_algorithms,
            )
        }
        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            self.provider
                .signature_verification_algorithms
                .supported_schemes()
        }
    }

    /// Asks for a client certificate but does not require one; any
    /// certificate whose key signs the handshake is taken, and its
    /// fingerprint identifies the sender.
    #[derive(Debug)]
    struct AnyClient {
        provider: Arc<CryptoProvider>,
    }
    impl ClientCertVerifier for AnyClient {
        fn offer_client_auth(&self) -> bool {
            true
        }
        fn client_auth_mandatory(&self) -> bool {
            false
        }
        fn root_hint_subjects(&self) -> &[DistinguishedName] {
            &[]
        }
        fn verify_client_cert(
            &self,
            _: &CertificateDer<'_>,
            _: &[CertificateDer<'_>],
            _: UnixTime,
        ) -> Result<ClientCertVerified, rustls::Error> {
            Ok(ClientCertVerified::assertion())
        }
        fn verify_tls12_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            verify_tls12_signature(
                message,
                cert,
                dss,
                &self.provider.signature_verification_algorithms,
            )
        }
        fn verify_tls13_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            verify_tls13_signature(
                message,
                cert,
                dss,
                &self.provider.signature_verification_algorithms,
            )
        }
        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            self.provider
                .signature_verification_algorithms
                .supported_schemes()
        }
    }

    fn key(id: &super::Identity) -> PrivateKeyDer<'static> {
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(id.key.clone()))
    }

    pub(super) fn server_config(id: &super::Identity) -> Result<Arc<rustls::ServerConfig>, String> {
        let provider = provider();
        let mut cfg = rustls::ServerConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .map_err(|e| e.to_string())?
            .with_client_cert_verifier(Arc::new(AnyClient { provider }))
            .with_single_cert(vec![CertificateDer::from(id.cert.clone())], key(id))
            .map_err(|e| format!("tls: {e}"))?;
        cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(Arc::new(cfg))
    }

    /// A client that presents this device's certificate and talks only to
    /// the peer whose certificate has `fingerprint`.
    pub(super) fn client_config(
        id: &super::Identity,
        fingerprint: &str,
    ) -> Result<Arc<rustls::ClientConfig>, String> {
        let provider = provider();
        let mut cfg = rustls::ClientConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .map_err(|e| e.to_string())?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(Pinned {
                fingerprint: fingerprint.to_ascii_uppercase(),
                provider,
            }))
            .with_client_auth_cert(vec![CertificateDer::from(id.cert.clone())], key(id))
            .map_err(|e| format!("tls: {e}"))?;
        cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(Arc::new(cfg))
    }
}

// ── Devices ───────────────────────────────────────────────────────────────

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase")]
struct InfoDto {
    #[serde(default)]
    alias: String,
    #[serde(default)]
    version: String,
    #[serde(default)]
    device_model: Option<String>,
    #[serde(default)]
    device_type: Option<String>,
    #[serde(default)]
    fingerprint: String,
    #[serde(default)]
    port: Option<u16>,
    #[serde(default)]
    protocol: Option<String>,
    #[serde(default)]
    download: Option<bool>,
    /// Multicast only: true for an announcement that wants an answer.
    #[serde(default)]
    announce: Option<bool>,
    /// Protocol 1 name of `announce`.
    #[serde(default)]
    announcement: Option<bool>,
}

/// A device seen on the network.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub(crate) struct Device {
    pub fingerprint: String,
    pub alias: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub kind: String,
    pub ip: String,
    pub port: u16,
    pub protocol: String,
    pub seen: u64,
}
fn devices_path() -> PathBuf {
    state_dir().join("localsend-devices.json")
}
static DEVICES_FILE: Mutex<()> = Mutex::new(());
pub(crate) fn read_devices() -> Vec<Device> {
    fs::read(devices_path())
        .ok()
        .and_then(|b| serde_json::from_slice::<Vec<Device>>(&b).ok())
        .unwrap_or_default()
}
fn remember_device(device: Device) {
    let _guard = DEVICES_FILE.lock().unwrap_or_else(|e| e.into_inner());
    let now = now_secs();
    let mut all: Vec<Device> = read_devices()
        .into_iter()
        .filter(|d| d.fingerprint != device.fingerprint)
        .filter(|d| now.saturating_sub(d.seen) < 7 * 24 * 3600)
        .collect();
    all.push(device);
    all.sort_by_key(|d| std::cmp::Reverse(d.seen));
    all.truncate(64);
    if private_dir(&state_dir()).is_err() {
        return;
    }
    let path = devices_path();
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    if let Ok(data) = serde_json::to_vec_pretty(&all) {
        if fs::write(&tmp, data).is_ok() && private_file(&tmp).is_ok() {
            let _ = fs::rename(&tmp, &path);
        }
    }
}
fn device_from(info: &InfoDto, ip: IpAddr, fingerprint: &str) -> Option<Device> {
    let port = info.port.unwrap_or(PORT);
    let protocol = match info.protocol.as_deref() {
        Some("http") => "http",
        _ => "https",
    };
    if fingerprint.is_empty() || fingerprint.len() > 128 || port == 0 {
        return None;
    }
    let clean =
        |s: &str, n: usize| -> String { s.chars().filter(|c| !c.is_control()).take(n).collect() };
    Some(Device {
        fingerprint: clean(fingerprint, 128),
        alias: clean(&info.alias, 64),
        model: clean(info.device_model.as_deref().unwrap_or(""), 64),
        kind: clean(info.device_type.as_deref().unwrap_or("desktop"), 16),
        ip: ip.to_string(),
        port,
        protocol: protocol.into(),
        seen: now_secs(),
    })
}

/// Known devices: senders that are accepted without asking (in `known`
/// mode). Identified by their certificate fingerprint.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub(crate) struct Known {
    pub fingerprint: String,
    pub alias: String,
    pub added: u64,
}
fn known_path() -> PathBuf {
    config_dir().join("localsend-known.json")
}
pub(crate) fn read_known() -> Vec<Known> {
    fs::read(known_path())
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}
fn write_known(list: &[Known]) -> Result<(), String> {
    ensure_dirs()?;
    let path = known_path();
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    fs::write(
        &tmp,
        serde_json::to_vec_pretty(list).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    private_file(&tmp)?;
    fs::rename(&tmp, &path).map_err(|e| e.to_string())
}
static KNOWN_FILE: Mutex<()> = Mutex::new(());
pub(crate) fn add_known(fingerprint: &str, alias: &str) -> Result<(), String> {
    let fingerprint = fingerprint.trim().to_ascii_uppercase();
    if fingerprint.len() != 64 || !fingerprint.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("a fingerprint is 64 hex digits (SHA-256 of the certificate)".into());
    }
    let _guard = KNOWN_FILE.lock().unwrap_or_else(|e| e.into_inner());
    let mut list = read_known();
    list.retain(|k| k.fingerprint != fingerprint);
    list.push(Known {
        fingerprint,
        alias: alias.chars().filter(|c| !c.is_control()).take(64).collect(),
        added: now_secs(),
    });
    write_known(&list)
}
fn is_known(fingerprint: &str) -> bool {
    read_known().iter().any(|k| k.fingerprint == fingerprint)
}

// ── Received transfers ────────────────────────────────────────────────────

#[derive(Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
struct FileDto {
    #[serde(default)]
    id: String,
    #[serde(default)]
    file_name: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    file_type: String,
    #[serde(default)]
    sha256: Option<String>,
    #[serde(default)]
    preview: Option<String>,
}
#[derive(Deserialize)]
struct PrepareUpload {
    info: InfoDto,
    files: HashMap<String, FileDto>,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum FileState {
    Pending,
    Receiving,
    Done,
    Failed,
}
struct SessionFile {
    rel: PathBuf,
    size: u64,
    sha256: Option<String>,
    mime: String,
    token: String,
    state: FileState,
    saved: Option<PathBuf>,
}
struct Session {
    id: String,
    ip: IpAddr,
    alias: String,
    folder: PathBuf,
    files: HashMap<String, SessionFile>,
    last: u64,
}
enum Slot {
    Free,
    /// A request waits for Accept or Decline.
    Asking(IpAddr),
    Active(Session),
}

/// A file name from a sender, made safe as a path below the receive folder:
/// separators split it into folders, `.`/`..`/empty parts are dropped,
/// leading dots removed (no hidden files), control characters dropped and
/// each part kept to 200 bytes.
pub(crate) fn safe_relative(name: &str) -> PathBuf {
    let mut out = PathBuf::new();
    let parts: Vec<&str> = name.split(['/', '\\']).collect();
    let mut depth = 0;
    for (i, part) in parts.iter().enumerate() {
        let clean: String = part.chars().filter(|c| !c.is_control()).collect();
        let clean = clean.trim().trim_start_matches('.').trim().to_string();
        if clean.is_empty() || (clean.chars().all(|c| c == '.')) {
            continue;
        }
        let last = i + 1 == parts.len();
        if !last && depth >= 16 {
            continue;
        }
        out.push(truncate_name(&clean, 200));
        depth += 1;
    }
    if out.as_os_str().is_empty() {
        out.push("file");
    }
    out
}
fn truncate_name(name: &str, max: usize) -> String {
    if name.len() <= max {
        return name.to_string();
    }
    let (stem, ext) = match name.rfind('.') {
        Some(i) if name.len() - i <= 16 && i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    };
    let mut cut = max.saturating_sub(ext.len());
    while cut > 0 && !stem.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}{}", &stem[..cut], ext)
}
/// `path` if free, else `name (1).ext`, `name (2).ext`, ...
fn unique_path(path: &Path) -> PathBuf {
    if fs::symlink_metadata(path).is_err() {
        return path.to_path_buf();
    }
    let parent = path.parent().unwrap_or(Path::new("."));
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => (name[..i].to_string(), name[i..].to_string()),
        _ => (name.clone(), String::new()),
    };
    for n in 1..10_000 {
        let candidate = parent.join(format!("{stem} ({n}){ext}"));
        if fs::symlink_metadata(&candidate).is_err() {
            return candidate;
        }
    }
    parent.join(format!("{stem} ({}){ext}", now_id()))
}
/// Create the folders of `rel` below `base`, refusing anything that is not a
/// real directory (a symlink planted there must not redirect the write).
fn make_dirs(base: &Path, rel: &Path) -> Result<PathBuf, String> {
    let mut dir = base.to_path_buf();
    fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    if let Some(parent) = rel.parent() {
        for part in parent.components() {
            dir.push(part);
            match fs::symlink_metadata(&dir) {
                Ok(m) if m.file_type().is_dir() => {}
                Ok(_) => return Err(format!("{} is not a folder", dir.display())),
                Err(_) => fs::create_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))?,
            }
        }
    }
    Ok(dir)
}
fn free_bytes(path: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: c is a valid NUL-terminated path and st a valid out pointer.
    let rc = unsafe { libc::statvfs(c.as_ptr(), &mut st) };
    (rc == 0).then(|| (st.f_bavail as u64).saturating_mul(st.f_frsize as u64))
}

// ── HTTP ──────────────────────────────────────────────────────────────────

struct Request {
    method: String,
    path: String,
    query: HashMap<String, String>,
    headers: Vec<(String, String)>,
    early: Vec<u8>,
}
impl Request {
    fn header(&self, name: &str) -> &str {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
            .unwrap_or("")
    }
}
fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' if i + 2 < b.len() => {
                let h = std::str::from_utf8(&b[i + 1..i + 3])
                    .ok()
                    .and_then(|h| u8::from_str_radix(h, 16).ok());
                match h {
                    Some(v) => {
                        out.push(v);
                        i += 3;
                    }
                    None => {
                        out.push(b'%');
                        i += 1;
                    }
                }
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}
fn read_request<S: Read>(stream: &mut S) -> Result<Request, u16> {
    let mut data = Vec::with_capacity(1024);
    let mut buf = [0u8; 4096];
    let end = loop {
        if let Some(pos) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        if data.len() > HEAD_LIMIT {
            return Err(431);
        }
        match stream.read(&mut buf) {
            Ok(0) => return Err(0),
            Ok(n) => data.extend_from_slice(&buf[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return Err(0),
        }
    };
    let head = std::str::from_utf8(&data[..end]).map_err(|_| 400u16)?;
    let mut lines = head.split("\r\n");
    let mut parts = lines.next().unwrap_or_default().split(' ');
    let (Some(method), Some(target), Some(version)) = (parts.next(), parts.next(), parts.next())
    else {
        return Err(400);
    };
    if !version.starts_with("HTTP/1.") || !target.starts_with('/') {
        return Err(400);
    }
    let (path, qs) = target.split_once('?').unwrap_or((target, ""));
    let mut query = HashMap::new();
    for pair in qs.split('&').filter(|p| !p.is_empty()).take(32) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        query.insert(percent_decode(k), percent_decode(v));
    }
    let mut headers = Vec::new();
    for line in lines {
        let Some((k, v)) = line.split_once(':') else {
            return Err(400);
        };
        if headers.len() >= 64 {
            return Err(431);
        }
        headers.push((k.trim().to_string(), v.trim().to_string()));
    }
    Ok(Request {
        method: method.to_string(),
        path: path.to_string(),
        query,
        headers,
        early: data[end + 4..].to_vec(),
    })
}

/// A request body: Content-Length or chunked, starting with the bytes that
/// came with the head.
struct Body<'a, S: Read> {
    stream: &'a mut S,
    early: Vec<u8>,
    pos: usize,
    /// Bytes left in the body (Content-Length) or in the current chunk.
    left: u64,
    chunked: bool,
    done: bool,
}
impl<'a, S: Read> Body<'a, S> {
    fn new(stream: &'a mut S, req: &Request) -> Result<Self, u16> {
        let te = req.header("Transfer-Encoding").to_ascii_lowercase();
        let chunked = te.contains("chunked");
        let left = if chunked {
            0
        } else {
            let cl = req.header("Content-Length");
            if cl.is_empty() {
                0
            } else {
                cl.parse::<u64>().map_err(|_| 400u16)?
            }
        };
        Ok(Body {
            stream,
            early: req.early.clone(),
            pos: 0,
            left,
            chunked,
            done: !chunked && left == 0,
        })
    }
    fn raw(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.pos < self.early.len() {
            let n = buf.len().min(self.early.len() - self.pos);
            buf[..n].copy_from_slice(&self.early[self.pos..self.pos + n]);
            self.pos += n;
            return Ok(n);
        }
        self.stream.read(buf)
    }
    fn raw_byte(&mut self) -> std::io::Result<u8> {
        let mut b = [0u8; 1];
        match self.raw(&mut b)? {
            0 => Err(std::io::ErrorKind::UnexpectedEof.into()),
            _ => Ok(b[0]),
        }
    }
    fn raw_line(&mut self) -> std::io::Result<String> {
        let mut line = Vec::new();
        loop {
            let b = self.raw_byte()?;
            if b == b'\n' {
                break;
            }
            if line.len() > 1024 {
                return Err(std::io::ErrorKind::InvalidData.into());
            }
            line.push(b);
        }
        Ok(String::from_utf8_lossy(&line).trim().to_string())
    }
    fn read_all(&mut self, limit: usize) -> Result<Vec<u8>, u16> {
        let mut out = Vec::new();
        let mut buf = [0u8; 16 * 1024];
        loop {
            match self.read(&mut buf) {
                Ok(0) => return Ok(out),
                Ok(n) => {
                    if out.len() + n > limit {
                        return Err(413);
                    }
                    out.extend_from_slice(&buf[..n]);
                }
                Err(_) => return Err(400),
            }
        }
    }
}
impl<S: Read> Read for Body<'_, S> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.done || buf.is_empty() {
            return Ok(0);
        }
        if self.chunked && self.left == 0 {
            let line = self.raw_line()?;
            let size = line.split(';').next().unwrap_or("").trim();
            let size = u64::from_str_radix(size, 16)
                .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidData))?;
            if size == 0 {
                // Trailers end with an empty line.
                while !self.raw_line()?.is_empty() {}
                self.done = true;
                return Ok(0);
            }
            self.left = size;
        }
        let want = (buf.len() as u64).min(self.left) as usize;
        let n = self.raw(&mut buf[..want])?;
        if n == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        self.left -= n as u64;
        if self.left == 0 {
            if self.chunked {
                // The CRLF after the chunk data.
                let _ = self.raw_line()?;
            } else {
                self.done = true;
            }
        }
        Ok(n)
    }
}

fn status_text(code: u16) -> &'static str {
    match code {
        200 => "OK",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        413 => "Payload Too Large",
        422 => "Unprocessable Entity",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        507 => "Insufficient Storage",
        _ => "Internal Server Error",
    }
}
fn respond<S: Write>(stream: &mut S, code: u16, body: &str) {
    let head = if code == 204 {
        "HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n".to_string()
    } else {
        format!(
            "HTTP/1.1 {code} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            status_text(code),
            body.len()
        )
    };
    let _ = stream.write_all(head.as_bytes());
    if code != 204 {
        let _ = stream.write_all(body.as_bytes());
    }
    let _ = stream.flush();
}
fn message(text: &str) -> String {
    serde_json::json!({ "message": text }).to_string()
}

// ── The service ───────────────────────────────────────────────────────────

/// What a running service decides with; shared by its threads.
pub(crate) struct Shared {
    identity: Identity,
    settings: Mutex<Settings>,
    /// false: a temporary discovery service of `send`/`devices`, which
    /// never accepts transfers.
    receive: bool,
    port: u16,
    https: bool,
    slot: Mutex<Slot>,
    connections: AtomicUsize,
    rate: Mutex<HashMap<IpAddr, (u64, u32)>>,
    pins: Mutex<HashMap<IpAddr, (u64, u32)>>,
    answering: AtomicUsize,
    stop: AtomicBool,
    /// Devices seen by this service (also written to the devices file).
    seen: Mutex<Vec<Device>>,
}
impl Shared {
    fn info(&self) -> serde_json::Value {
        let s = self.settings.lock().unwrap_or_else(|e| e.into_inner());
        serde_json::json!({
            "alias": s.alias(),
            "version": PROTOCOL_VERSION,
            "deviceModel": DEVICE_MODEL,
            "deviceType": "desktop",
            "fingerprint": self.identity.fingerprint,
            "port": self.port,
            "protocol": if self.https { "https" } else { "http" },
            "download": false,
        })
    }
    fn settings(&self) -> Settings {
        self.settings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
    fn saw(&self, device: Device) {
        if device.fingerprint == self.identity.fingerprint {
            return;
        }
        {
            let mut seen = self.seen.lock().unwrap_or_else(|e| e.into_inner());
            seen.retain(|d| d.fingerprint != device.fingerprint);
            seen.push(device.clone());
        }
        remember_device(device);
    }
    /// false when `ip` sent too many requests recently.
    fn allow(&self, ip: IpAddr) -> bool {
        let now = now_secs();
        let mut rate = self.rate.lock().unwrap_or_else(|e| e.into_inner());
        if rate.len() > 1024 {
            rate.retain(|_, (start, _)| now.saturating_sub(*start) < RATE_WINDOW_SECS);
        }
        let entry = rate.entry(ip).or_insert((now, 0));
        if now.saturating_sub(entry.0) >= RATE_WINDOW_SECS {
            *entry = (now, 0);
        }
        entry.1 += 1;
        entry.1 <= RATE_LIMIT
    }
}

/// Only the local network, Tailscale and loopback may talk to the service.
pub(crate) fn allowed_source(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            v4.is_private()
                || v4.is_link_local()
                || v4.is_loopback()
                || (o[0] == 100 && (o[1] & 0xc0) == 64)
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return allowed_source(IpAddr::V4(v4));
            }
            let s = v6.segments();
            v6.is_loopback() || (s[0] & 0xfe00) == 0xfc00 || (s[0] & 0xffc0) == 0xfe80
        }
    }
}

trait Conn: Read + Write {}
impl<T: Read + Write> Conn for T {}

fn handle_connection(shared: Arc<Shared>, tcp: TcpStream, tls: Option<Arc<rustls::ServerConfig>>) {
    let Ok(peer) = tcp.peer_addr() else {
        return;
    };
    let ip = peer.ip();
    let _ = tcp.set_read_timeout(Some(IO_TIMEOUT));
    let _ = tcp.set_write_timeout(Some(IO_TIMEOUT));
    let _ = tcp.set_nodelay(true);
    match tls {
        Some(cfg) => {
            let Ok(conn) = rustls::ServerConnection::new(cfg) else {
                return;
            };
            let mut stream = rustls::StreamOwned::new(conn, tcp);
            while stream.conn.is_handshaking() {
                if stream.conn.complete_io(&mut stream.sock).is_err() {
                    return;
                }
            }
            let client = stream
                .conn
                .peer_certificates()
                .and_then(|c| c.first())
                .map(|c| fingerprint_of(c));
            serve_request(&shared, &mut stream, ip, client);
            stream.conn.send_close_notify();
            let _ = stream.flush();
        }
        None => {
            let mut stream = tcp;
            serve_request(&shared, &mut stream, ip, None);
        }
    }
}

fn serve_request<S: Conn>(
    shared: &Arc<Shared>,
    stream: &mut S,
    ip: IpAddr,
    client: Option<String>,
) {
    let req = match read_request(stream) {
        Ok(r) => r,
        Err(0) => return,
        Err(code) => return respond(stream, code, &message("bad request")),
    };
    let upload = req.path == "/api/localsend/v2/upload";
    if !upload && !shared.allow(ip) {
        return respond(stream, 429, &message("Too many requests"));
    }
    let (code, body) = match (req.method.as_str(), req.path.as_str()) {
        ("POST", "/api/localsend/v2/register") => register(shared, stream, &req, ip, client),
        ("GET" | "POST", "/api/localsend/v2/info") => (200, shared.info().to_string()),
        ("POST", "/api/localsend/v2/prepare-upload") => {
            prepare_upload(shared, stream, &req, ip, client)
        }
        ("POST", "/api/localsend/v2/upload") => upload_file(shared, stream, &req, ip),
        ("POST", "/api/localsend/v2/cancel") => cancel(shared, &req, ip),
        _ => (404, message("Not found")),
    };
    respond(stream, code, &body);
}

fn register<S: Conn>(
    shared: &Arc<Shared>,
    stream: &mut S,
    req: &Request,
    ip: IpAddr,
    client: Option<String>,
) -> (u16, String) {
    let Ok(mut body) = Body::new(stream, req) else {
        return (400, message("bad body"));
    };
    let Ok(bytes) = body.read_all(64 * 1024) else {
        return (400, message("bad body"));
    };
    if let Ok(info) = serde_json::from_slice::<InfoDto>(&bytes) {
        // With a client certificate the claimed fingerprint must match it.
        let claimed = info.fingerprint.to_ascii_uppercase();
        let fingerprint = match &client {
            Some(cert) if *cert == claimed => Some(cert.clone()),
            Some(_) => None,
            None => Some(info.fingerprint.clone()),
        };
        if let Some(fp) = fingerprint {
            if let Some(device) = device_from(&info, ip, &fp) {
                shared.saw(device);
            }
        }
    }
    let mut info = shared.info();
    if let Some(obj) = info.as_object_mut() {
        obj.remove("port");
        obj.remove("protocol");
    }
    (200, info.to_string())
}

fn prepare_upload<S: Conn>(
    shared: &Arc<Shared>,
    stream: &mut S,
    req: &Request,
    ip: IpAddr,
    client: Option<String>,
) -> (u16, String) {
    if !shared.receive {
        return (403, message("Not receiving"));
    }
    let settings = shared.settings();
    if let Some(pin) = settings.pin() {
        let now = now_secs();
        let mut pins = shared.pins.lock().unwrap_or_else(|e| e.into_inner());
        let entry = pins.entry(ip).or_insert((now, 0));
        if now.saturating_sub(entry.0) > PIN_BLOCK_SECS {
            *entry = (now, 0);
        }
        if entry.1 >= PIN_ATTEMPTS {
            return (429, message("Too many requests"));
        }
        match req.query.get("pin") {
            Some(given) if super::secrets_equal(given, &pin) => {
                pins.remove(&ip);
            }
            Some(_) => {
                entry.1 += 1;
                entry.0 = now;
                return (401, message("Invalid PIN"));
            }
            None => return (401, message("PIN required")),
        }
    }
    let Ok(mut body) = Body::new(stream, req) else {
        return (400, message("Invalid body"));
    };
    let bytes = match body.read_all(JSON_LIMIT) {
        Ok(b) => b,
        Err(code) => return (code, message("Invalid body")),
    };
    let Ok(prep) = serde_json::from_slice::<PrepareUpload>(&bytes) else {
        return (400, message("Invalid body"));
    };
    if prep.files.is_empty() || prep.files.len() > MAX_FILES {
        return (400, message("Invalid body"));
    }
    // The sender's identity: its certificate if it showed one.
    let verified = client.clone();
    let sender_fp = verified
        .clone()
        .unwrap_or_else(|| prep.info.fingerprint.clone());
    let alias = {
        let a: String = prep
            .info
            .alias
            .chars()
            .filter(|c| !c.is_control())
            .take(64)
            .collect();
        if a.trim().is_empty() {
            "LocalSend device".to_string()
        } else {
            a
        }
    };
    if let Some(device) = device_from(&prep.info, ip, &sender_fp) {
        if verified.is_some() || client.is_none() {
            shared.saw(device);
        }
    }
    // Claim the single session slot.
    {
        let mut slot = shared.slot.lock().unwrap_or_else(|e| e.into_inner());
        expire_session(&mut slot);
        if !matches!(*slot, Slot::Free) {
            return (409, message("Blocked by another session"));
        }
        *slot = Slot::Asking(ip);
    }
    let release = |shared: &Shared| {
        let mut slot = shared.slot.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(*slot, Slot::Asking(_)) {
            *slot = Slot::Free;
        }
    };
    let total: u64 = prep.files.values().map(|f| f.size).sum();
    // A text message: one text/plain file carrying its content as preview.
    let text = if prep.files.len() == 1 {
        prep.files.values().next().and_then(|f| {
            let p = f.preview.as_ref()?;
            (f.file_type.starts_with("text/plain") && p.len() <= MESSAGE_LIMIT).then(|| p.clone())
        })
    } else {
        None
    };
    let folder = settings.folder();
    if text.is_none() {
        let limit = settings.max_size_mb.saturating_mul(1024 * 1024);
        if limit > 0 && total > limit {
            release(shared);
            notify_plain(
                "LocalSend transfer declined",
                &format!(
                    "{alias} wanted to send {}, more than the limit",
                    size_text(total)
                ),
            );
            return (403, message("Too large"));
        }
        let _ = fs::create_dir_all(&folder);
        if let Some(free) = free_bytes(&folder) {
            if total.saturating_add(KEEP_FREE_BYTES) > free {
                release(shared);
                notify_plain(
                    "LocalSend transfer declined",
                    &format!(
                        "Not enough disk space for {} from {alias}",
                        size_text(total)
                    ),
                );
                return (507, message("Not enough disk space"));
            }
        }
    }
    let known = verified.as_deref().is_some_and(is_known);
    let decision = match settings.accept_mode() {
        AcceptMode::KnownOnly if known => Decision::Accept,
        AcceptMode::KnownOnly => Decision::Decline,
        AcceptMode::Known if known => Decision::Accept,
        _ => ask(
            &alias,
            &prep.files,
            text.as_deref(),
            verified.is_some(),
            total,
        ),
    };
    let decision = match decision {
        Decision::Remember => {
            if let Some(fp) = &verified {
                let _ = add_known(fp, &alias);
            }
            Decision::Accept
        }
        d => d,
    };
    if decision != Decision::Accept {
        release(shared);
        return (403, message("Rejected"));
    }
    if let Some(text) = text {
        release(shared);
        store_text(&alias, &text);
        return (204, String::new());
    }
    let mut files = HashMap::new();
    let mut tokens = serde_json::Map::new();
    for (id, f) in prep.files {
        let mut b = [0u8; 16];
        rand::thread_rng().fill_bytes(&mut b);
        let token = hex::encode(b);
        tokens.insert(id.clone(), serde_json::Value::String(token.clone()));
        let _ = &f.id;
        files.insert(
            id,
            SessionFile {
                rel: safe_relative(&f.file_name),
                size: f.size,
                sha256: f
                    .sha256
                    .filter(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit())),
                mime: f.file_type.chars().take(100).collect(),
                token,
                state: FileState::Pending,
                saved: None,
            },
        );
    }
    let mut b = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut b);
    let session_id = hex::encode(b);
    {
        let mut slot = shared.slot.lock().unwrap_or_else(|e| e.into_inner());
        *slot = Slot::Active(Session {
            id: session_id.clone(),
            ip,
            alias,
            folder,
            files,
            last: now_secs(),
        });
    }
    (
        200,
        serde_json::json!({ "sessionId": session_id, "files": tokens }).to_string(),
    )
}

/// Close a session that has been idle too long, keeping what arrived.
fn expire_session(slot: &mut Slot) {
    let idle = match slot {
        Slot::Active(s) => now_secs().saturating_sub(s.last) > SESSION_IDLE_SECS,
        _ => false,
    };
    if idle {
        if let Slot::Active(s) = std::mem::replace(slot, Slot::Free) {
            finish_session(s, "timed out");
        }
    }
}

fn upload_file<S: Conn>(
    shared: &Arc<Shared>,
    stream: &mut S,
    req: &Request,
    ip: IpAddr,
) -> (u16, String) {
    let (Some(session_id), Some(file_id), Some(token)) = (
        req.query.get("sessionId"),
        req.query.get("fileId"),
        req.query.get("token"),
    ) else {
        return (400, message("Missing parameters"));
    };
    let (rel, size, sha, folder) = {
        let mut slot = shared.slot.lock().unwrap_or_else(|e| e.into_inner());
        let Slot::Active(session) = &mut *slot else {
            return (403, message("Invalid token or IP address"));
        };
        if session.id != *session_id || session.ip != ip {
            return (403, message("Invalid token or IP address"));
        }
        let folder = session.folder.clone();
        let Some(file) = session.files.get_mut(file_id) else {
            return (403, message("Invalid token or IP address"));
        };
        if !super::secrets_equal(&file.token, token) || file.state != FileState::Pending {
            return (403, message("Invalid token or IP address"));
        }
        file.state = FileState::Receiving;
        session.last = now_secs();
        (
            session.files[file_id].rel.clone(),
            session.files[file_id].size,
            session.files[file_id].sha256.clone(),
            folder,
        )
    };
    let result = receive_file(stream, req, &folder, &rel, size, sha.as_deref());
    let mut slot = shared.slot.lock().unwrap_or_else(|e| e.into_inner());
    let Slot::Active(session) = &mut *slot else {
        // Cancelled meanwhile: drop what arrived.
        if let Ok(path) = result {
            let _ = fs::remove_file(path);
        }
        return (403, message("Cancelled"));
    };
    if session.id != *session_id {
        return (403, message("Cancelled"));
    }
    session.last = now_secs();
    let (code, body) = match &result {
        Ok(_) => (200, String::new()),
        Err((code, msg)) => (*code, message(msg)),
    };
    if let Some(file) = session.files.get_mut(file_id) {
        match result {
            Ok(path) => {
                file.state = FileState::Done;
                file.saved = Some(path);
            }
            Err(_) => file.state = FileState::Failed,
        }
    }
    let finished = session
        .files
        .values()
        .all(|f| matches!(f.state, FileState::Done | FileState::Failed));
    if finished {
        if let Slot::Active(s) = std::mem::replace(&mut *slot, Slot::Free) {
            drop(slot);
            finish_session(s, "");
        }
    }
    if code == 200 {
        (200, String::new())
    } else {
        (code, body)
    }
}

/// Stream one upload into `folder/rel` through a hidden part file.
fn receive_file<S: Conn>(
    stream: &mut S,
    req: &Request,
    folder: &Path,
    rel: &Path,
    size: u64,
    sha: Option<&str>,
) -> Result<PathBuf, (u16, String)> {
    let dir = make_dirs(folder, rel).map_err(|e| (500, e))?;
    let name = rel
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "file".into());
    let mut b = [0u8; 4];
    rand::thread_rng().fill_bytes(&mut b);
    let part = dir.join(format!(
        ".{}.{}.nirushare-part",
        hex::encode(b),
        truncate_name(&name, 180)
    ));
    let mut out = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&part)
        .map_err(|e| (500, e.to_string()))?;
    let mut body = Body::new(stream, req).map_err(|c| (c, "bad body".to_string()))?;
    let mut hasher = Sha256::new();
    let mut got: u64 = 0;
    let mut buf = vec![0u8; 256 * 1024];
    let fail = |part: &Path, code: u16, msg: &str| {
        let _ = fs::remove_file(part);
        Err((code, msg.to_string()))
    };
    loop {
        let n = match body.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) => return fail(&part, 400, "transfer broken off"),
        };
        got += n as u64;
        if got > size {
            return fail(&part, 400, "more data than announced");
        }
        hasher.update(&buf[..n]);
        if out.write_all(&buf[..n]).is_err() {
            return fail(&part, 500, "could not write the file");
        }
    }
    if got != size {
        return fail(&part, 400, "transfer broken off");
    }
    if let Some(expected) = sha {
        if !hex::encode(hasher.finalize()).eq_ignore_ascii_case(expected) {
            return fail(&part, 422, "Checksum mismatch");
        }
    }
    if out.sync_all().is_err() {
        return fail(&part, 500, "could not write the file");
    }
    drop(out);
    let target = unique_path(&dir.join(&name));
    if fs::rename(&part, &target).is_err() {
        return fail(&part, 500, "could not save the file");
    }
    Ok(target)
}

fn cancel(shared: &Arc<Shared>, req: &Request, ip: IpAddr) -> (u16, String) {
    let mut slot = shared.slot.lock().unwrap_or_else(|e| e.into_inner());
    let matches = match &*slot {
        Slot::Active(s) => s.ip == ip && req.query.get("sessionId").is_none_or(|id| *id == s.id),
        Slot::Asking(a) => *a == ip,
        Slot::Free => false,
    };
    if !matches {
        return (403, message("No such session"));
    }
    // An asking request finds the slot free and gives up.
    if let Slot::Active(s) = std::mem::replace(&mut *slot, Slot::Free) {
        drop(slot);
        finish_session(s, "cancelled by the sender");
    }
    (200, String::new())
}

/// Put what arrived in a session into the inbox and say so.
fn finish_session(session: Session, reason: &str) {
    let mut saved: Vec<(PathBuf, String)> = session
        .files
        .values()
        .filter_map(|f| f.saved.clone().map(|p| (p, f.mime.clone())))
        .collect();
    saved.sort();
    let failed = session
        .files
        .values()
        .filter(|f| f.state != FileState::Done)
        .count();
    if saved.is_empty() {
        notify_plain(
            "LocalSend transfer not received",
            &format!(
                "Nothing arrived from {}{}",
                session.alias,
                if reason.is_empty() {
                    String::new()
                } else {
                    format!(" ({reason})")
                }
            ),
        );
        return;
    }
    let (kind, name, path) = if saved.len() == 1 {
        let (p, mime) = &saved[0];
        let kind = if mime.starts_with("image/") {
            "image"
        } else {
            "file"
        };
        let name = p
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        (kind, name, p.clone())
    } else {
        let dir = common_dir(&saved.iter().map(|(p, _)| p.clone()).collect::<Vec<_>>())
            .unwrap_or_else(|| session.folder.clone());
        ("files", format!("{} files", saved.len()), dir)
    };
    let item = InboxItem {
        id: now_id(),
        kind: kind.into(),
        name,
        sender: session.alias.clone(),
        received: now_secs(),
        path: path.display().to_string(),
        text: if failed > 0 {
            format!("{failed} file(s) did not arrive")
        } else {
            String::new()
        },
        read: false,
        files: saved.iter().map(|(p, _)| p.display().to_string()).collect(),
        via: "localsend".into(),
    };
    if save_inbox(&item).is_ok() {
        incoming_notice(&item);
    }
}
fn common_dir(paths: &[PathBuf]) -> Option<PathBuf> {
    let mut common = paths.first()?.parent()?.to_path_buf();
    for p in paths {
        while !p.starts_with(&common) {
            common = common.parent()?.to_path_buf();
        }
    }
    Some(common)
}
fn store_text(alias: &str, text: &str) {
    let item = InboxItem {
        id: now_id(),
        kind: "text".into(),
        name: "message".into(),
        sender: alias.to_string(),
        received: now_secs(),
        path: String::new(),
        text: text.to_string(),
        read: false,
        files: Vec::new(),
        via: "localsend".into(),
    };
    if save_inbox(&item).is_ok() {
        incoming_notice(&item);
    }
}
fn save_inbox(item: &InboxItem) -> Result<(), String> {
    ensure_dirs()?;
    let meta = data_dir().join("inbox").join(format!("{}.json", item.id));
    let tmp = meta.with_extension("part");
    fs::write(
        &tmp,
        serde_json::to_vec_pretty(item).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    private_file(&tmp)?;
    fs::rename(&tmp, &meta).map_err(|e| e.to_string())
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Decision {
    Accept,
    Remember,
    Decline,
}
fn size_text(bytes: u64) -> String {
    if bytes >= 1024 * 1024 * 1024 {
        format!("{:.1} GB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
    } else if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{} KB", bytes / 1024)
    } else {
        format!("{bytes} bytes")
    }
}
/// Ask in a notification: Accept, Always accept (only for senders with a
/// certificate) or Decline. No answer in time, or no notifications: Decline.
fn ask(
    alias: &str,
    files: &HashMap<String, FileDto>,
    text: Option<&str>,
    can_remember: bool,
    total: u64,
) -> Decision {
    #[cfg(feature = "test-transport")]
    if let Ok(d) = std::env::var("NIRUSHARE_TEST_DECIDE") {
        return match d.as_str() {
            "accept" => Decision::Accept,
            "remember" => Decision::Remember,
            _ => Decision::Decline,
        };
    }
    let (summary, body) = match text {
        Some(t) => {
            let short: String = t.chars().take(200).collect();
            (format!("{alias} wants to send a message"), short)
        }
        None => {
            let mut names: Vec<&str> = files.values().map(|f| f.file_name.as_str()).collect();
            names.sort();
            let mut list: Vec<String> = names
                .iter()
                .take(4)
                .map(|n| n.chars().take(60).collect())
                .collect();
            if names.len() > 4 {
                list.push(format!("and {} more", names.len() - 4));
            }
            (
                format!(
                    "{alias} wants to send {} ({})",
                    if files.len() == 1 {
                        "a file".to_string()
                    } else {
                        format!("{} files", files.len())
                    },
                    size_text(total)
                ),
                list.join("\n"),
            )
        }
    };
    let mut cmd = Command::new("notify-send");
    cmd.args([
        "--app-name",
        "NIRU Share",
        "--urgency",
        "critical",
        "--wait",
        "--expire-time",
        &ASK_TIMEOUT.as_millis().to_string(),
        "--action=accept=Accept",
    ]);
    if can_remember {
        cmd.arg(format!("--action=remember=Always accept from {alias}"));
    }
    cmd.args(["--action=decline=Decline", &summary, &body]);
    cmd.stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .stdin(std::process::Stdio::null());
    let Ok(mut child) = cmd.spawn() else {
        return Decision::Decline;
    };
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if start.elapsed() < ASK_TIMEOUT + Duration::from_secs(5) => {
                thread::sleep(Duration::from_millis(200))
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Decision::Decline;
            }
        }
    }
    let mut out = String::new();
    if let Some(mut s) = child.stdout.take() {
        let _ = s.read_to_string(&mut out);
    }
    match out.trim() {
        "accept" => Decision::Accept,
        "remember" => Decision::Remember,
        _ => Decision::Decline,
    }
}
fn notify_plain(summary: &str, body: &str) {
    if !super::notifications_enabled() {
        return;
    }
    let _ = Command::new("notify-send")
        .args(["--app-name", "NIRU Share", summary, body])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|mut c| thread::spawn(move || c.wait()));
}

// ── Discovery ─────────────────────────────────────────────────────────────

/// IPv4 addresses of interfaces that can carry multicast to the LAN (no
/// loopback, no Tailscale). NIRUSHARE_LOCALSEND_IFACE limits it to one
/// address (tests in network namespaces).
fn lan_addresses() -> Vec<Ipv4Addr> {
    if let Ok(only) = std::env::var("NIRUSHARE_LOCALSEND_IFACE") {
        if let Ok(ip) = only.parse() {
            return vec![ip];
        }
    }
    let mut out = Vec::new();
    for iface in if_addrs::get_if_addrs().unwrap_or_default() {
        if iface.is_loopback() || iface.name.starts_with("tailscale") {
            continue;
        }
        if let IpAddr::V4(ip) = iface.ip() {
            let o = ip.octets();
            if o[0] == 100 && (o[1] & 0xc0) == 64 {
                continue;
            }
            if !out.contains(&ip) {
                out.push(ip);
            }
        }
    }
    out
}
fn bind_multicast() -> Result<UdpSocket, String> {
    use socket2::{Domain, Protocol, Socket, Type};
    let s =
        Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)).map_err(|e| e.to_string())?;
    s.set_reuse_address(true).map_err(|e| e.to_string())?;
    s.set_reuse_port(true).map_err(|e| e.to_string())?;
    s.bind(&SocketAddr::from(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, port())).into())
        .map_err(|e| format!("UDP {}: {e}", port()))?;
    let mut joined = 0;
    for ip in lan_addresses() {
        if s.join_multicast_v4(&GROUP, &ip).is_ok() {
            joined += 1;
        }
    }
    if joined == 0 {
        // Nothing to join yet (no network): still listen; rejoin later.
        let _ = s.join_multicast_v4(&GROUP, &Ipv4Addr::UNSPECIFIED);
    }
    let _ = s.set_multicast_ttl_v4(1);
    let _ = s.set_multicast_loop_v4(true);
    Ok(s.into())
}
/// Send one announcement (`announce: true`) or answer (`false`) on every
/// LAN interface.
fn multicast_send(shared: &Shared, announce: bool) {
    use socket2::{Domain, Protocol, Socket, Type};
    let mut info = shared.info();
    info["announce"] = serde_json::Value::Bool(announce);
    // Protocol 1 peers read `announcement`.
    info["announcement"] = serde_json::Value::Bool(announce);
    let payload = info.to_string();
    for ip in lan_addresses() {
        let Ok(s) = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)) else {
            continue;
        };
        let _ = s.set_multicast_if_v4(&ip);
        let _ = s.set_multicast_ttl_v4(1);
        let _ = s.set_multicast_loop_v4(true);
        let _ = s.send_to(
            payload.as_bytes(),
            &SocketAddr::from(SocketAddrV4::new(GROUP, port())).into(),
        );
    }
}
/// The announcement burst LocalSend uses: a datagram is easily lost.
fn announce_burst(shared: Arc<Shared>) {
    thread::spawn(move || {
        for delay in [100, 500, 2000] {
            thread::sleep(Duration::from_millis(delay));
            if shared.stop.load(Ordering::Relaxed) {
                return;
            }
            multicast_send(&shared, true);
        }
    });
}
fn multicast_loop(shared: Arc<Shared>, sock: UdpSocket) {
    let _ = sock.set_read_timeout(Some(Duration::from_secs(30)));
    let mut buf = vec![0u8; 65536];
    while !shared.stop.load(Ordering::Relaxed) {
        let (n, from) = match sock.recv_from(&mut buf) {
            Ok(r) => r,
            Err(_) => continue,
        };
        if !allowed_source(from.ip()) {
            continue;
        }
        let Ok(info) = serde_json::from_slice::<InfoDto>(&buf[..n]) else {
            continue;
        };
        if info.fingerprint.is_empty()
            || info
                .fingerprint
                .eq_ignore_ascii_case(&shared.identity.fingerprint)
        {
            continue;
        }
        let wants_answer = info.announce.or(info.announcement).unwrap_or(false);
        if !wants_answer {
            // An answer by multicast (the fallback): remember the device;
            // sending pins its fingerprint anyway.
            if let Some(d) = device_from(&info, from.ip(), &info.fingerprint) {
                shared.saw(d);
            }
            continue;
        }
        if shared.answering.load(Ordering::Relaxed) >= 8 {
            continue;
        }
        shared.answering.fetch_add(1, Ordering::Relaxed);
        let shared = shared.clone();
        thread::spawn(move || {
            answer_announcement(&shared, &info, from.ip());
            shared.answering.fetch_sub(1, Ordering::Relaxed);
        });
    }
}
/// Answer an announcement with a register request (pinned to the announced
/// fingerprint over HTTPS); if that fails, answer by multicast.
fn answer_announcement(shared: &Shared, info: &InfoDto, ip: IpAddr) {
    let Some(device) = device_from(info, ip, &info.fingerprint) else {
        return;
    };
    let body = shared.info().to_string();
    let result = agent_for(&shared.identity, &device, Duration::from_secs(5)).and_then(|agent| {
        agent
            .post(&url(&device, "register", &[]))
            .set("Content-Type", "application/json")
            .send_string(&body)
            .map_err(|e| e.to_string())
    });
    match result {
        Ok(resp) => {
            let mut device = device;
            if let Ok(reply) = resp.into_json::<InfoDto>() {
                if !reply.alias.is_empty() {
                    device.alias = reply
                        .alias
                        .chars()
                        .filter(|c| !c.is_control())
                        .take(64)
                        .collect();
                }
            }
            shared.saw(device);
        }
        Err(_) => {
            shared.saw(device);
            multicast_send(shared, false);
        }
    }
}

fn url(device: &Device, route: &str, query: &[(&str, &str)]) -> String {
    let host = match device.ip.parse::<IpAddr>() {
        Ok(IpAddr::V6(v6)) => format!("[{v6}]"),
        _ => device.ip.clone(),
    };
    let mut u = format!(
        "{}://{host}:{}/api/localsend/v2/{route}",
        device.protocol, device.port
    );
    for (i, (k, v)) in query.iter().enumerate() {
        u.push(if i == 0 { '?' } else { '&' });
        u.push_str(k);
        u.push('=');
        u.push_str(&url_encode(v));
    }
    u
}
fn agent_for(id: &Identity, device: &Device, timeout: Duration) -> Result<ureq::Agent, String> {
    let mut b = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(5))
        .timeout_read(timeout)
        .timeout_write(Duration::from_secs(60))
        .redirects(0);
    if device.protocol == "https" {
        b = b.tls_config(tls::client_config(id, &device.fingerprint)?);
    }
    Ok(b.build())
}

// ── Running the service ───────────────────────────────────────────────────

struct Running {
    shared: Arc<Shared>,
}
impl Running {
    /// Bind TCP (port 53317, or any port for a temporary discovery service
    /// when 53317 is taken) and the multicast socket, and start the threads.
    fn start(identity: Identity, settings: Settings, receive: bool) -> Result<Running, String> {
        let bind_ip = std::env::var("NIRUSHARE_LOCALSEND_BIND")
            .ok()
            .and_then(|s| s.parse::<Ipv4Addr>().ok())
            .unwrap_or(Ipv4Addr::UNSPECIFIED);
        let listener = match TcpListener::bind((bind_ip, port())) {
            Ok(l) => l,
            Err(e) if !receive => TcpListener::bind((bind_ip, 0))
                .map_err(|e2| format!("TCP {PORT}: {e}; any port: {e2}"))?,
            Err(e) => return Err(format!("TCP {PORT}: {e}")),
        };
        let port = listener.local_addr().map_err(|e| e.to_string())?.port();
        let udp = bind_multicast()?;
        let https = settings.https;
        let tls_cfg = if https {
            Some(tls::server_config(&identity)?)
        } else {
            None
        };
        let shared = Arc::new(Shared {
            identity,
            settings: Mutex::new(settings),
            receive,
            port,
            https,
            slot: Mutex::new(Slot::Free),
            connections: AtomicUsize::new(0),
            rate: Mutex::new(HashMap::new()),
            pins: Mutex::new(HashMap::new()),
            answering: AtomicUsize::new(0),
            stop: AtomicBool::new(false),
            seen: Mutex::new(Vec::new()),
        });
        {
            let shared = shared.clone();
            thread::spawn(move || multicast_loop(shared, udp));
        }
        {
            let shared = shared.clone();
            thread::spawn(move || {
                for stream in listener.incoming() {
                    if shared.stop.load(Ordering::Relaxed) {
                        return;
                    }
                    let Ok(stream) = stream else {
                        thread::sleep(Duration::from_millis(100));
                        continue;
                    };
                    let ok = stream
                        .peer_addr()
                        .map(|a| allowed_source(a.ip()))
                        .unwrap_or(false);
                    if !ok || shared.connections.load(Ordering::Relaxed) >= MAX_CONNECTIONS {
                        continue;
                    }
                    shared.connections.fetch_add(1, Ordering::Relaxed);
                    let shared = shared.clone();
                    let tls_cfg = tls_cfg.clone();
                    thread::spawn(move || {
                        handle_connection(shared.clone(), stream, tls_cfg);
                        shared.connections.fetch_sub(1, Ordering::Relaxed);
                    });
                }
            });
        }
        announce_burst(shared.clone());
        Ok(Running { shared })
    }
    fn stop(self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        // Wake the accept loop so it drops the listener and frees the port.
        let _ = TcpStream::connect_timeout(
            &SocketAddr::from((Ipv4Addr::LOCALHOST, self.shared.port)),
            Duration::from_millis(300),
        );
    }
}

fn control_path() -> PathBuf {
    runtime_dir().join("localsend")
}
fn status_path() -> PathBuf {
    state_dir().join("localsend-status.json")
}
fn write_status(state: &str, detail: &str, fingerprint: &str) {
    let v = serde_json::json!({
        "state": state,
        "detail": detail,
        "pid": std::process::id(),
        "fingerprint": fingerprint,
        "since": now_secs(),
    });
    let path = status_path();
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    if fs::write(&tmp, v.to_string()).is_ok() && private_file(&tmp).is_ok() {
        let _ = fs::rename(&tmp, &path);
    }
}
/// A process of the LocalSend app itself; it needs port 53317.
fn localsend_app_running() -> bool {
    let Ok(rd) = fs::read_dir("/proc") else {
        return false;
    };
    // SAFETY: getuid has no preconditions.
    let me = unsafe { libc::getuid() };
    let own_ns = fs::read_link("/proc/self/ns/net").ok();
    use std::os::unix::fs::MetadataExt;
    for e in rd.flatten() {
        let name = e.file_name();
        let Some(pid) = name
            .to_str()
            .filter(|s| s.bytes().all(|b| b.is_ascii_digit()))
        else {
            continue;
        };
        if let Ok(comm) = fs::read_to_string(format!("/proc/{pid}/comm")) {
            // Only an app in this network namespace competes for the port.
            if comm.trim() == "localsend_app"
                && e.metadata().map(|m| m.uid() == me).unwrap_or(false)
                && fs::read_link(format!("/proc/{pid}/ns/net")).ok() == own_ns
            {
                return true;
            }
        }
    }
    false
}
fn settings_stamp() -> Option<std::time::SystemTime> {
    fs::metadata(settings_path())
        .and_then(|m| m.modified())
        .ok()
}

/// The LocalSend part of `nirushare serve`: started and stopped as the
/// settings say, paused while the LocalSend app runs. Control datagrams:
/// `reload`, `announce`.
pub(crate) fn daemon() {
    let sock = match bind_control() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("nirushare: LocalSend control socket: {e}");
            return;
        }
    };
    let mut running: Option<Running> = None;
    let mut applied: Option<Settings> = None;
    let mut stamp = None;
    let mut retry_at = Instant::now();
    let mut last_state = String::new();
    loop {
        let settings = load_settings();
        let app = settings.enabled && localsend_app_running();
        let want = settings.enabled && !app;
        let changed = applied.as_ref() != Some(&settings);
        // Restart when settings that the sockets depend on change.
        if let Some(r) = &running {
            let restart = applied
                .as_ref()
                .is_some_and(|a| a.https != settings.https || a.alias != settings.alias);
            if !want || restart {
                let r = running.take();
                if let Some(r) = r {
                    r.stop();
                }
            } else if changed {
                *r.shared.settings.lock().unwrap_or_else(|e| e.into_inner()) = settings.clone();
            }
        }
        let mut state = if !settings.enabled {
            ("off".to_string(), String::new())
        } else if app {
            (
                "paused".to_string(),
                "the LocalSend app is open and uses the port".to_string(),
            )
        } else {
            ("on".to_string(), String::new())
        };
        if want && running.is_none() && Instant::now() >= retry_at {
            match identity().and_then(|id| Running::start(id, settings.clone(), true)) {
                Ok(r) => {
                    eprintln!("nirushare: LocalSend receiving on port {PORT}");
                    running = Some(r);
                }
                Err(e) => {
                    retry_at = Instant::now() + Duration::from_secs(30);
                    state = ("error".into(), e);
                }
            }
        } else if want && running.is_none() {
            state = ("error".into(), last_state.clone());
        }
        applied = Some(settings.clone());
        let fp = running
            .as_ref()
            .map(|r| r.shared.identity.fingerprint.clone())
            .unwrap_or_default();
        let key = format!("{}:{}:{fp}", state.0, state.1);
        if key != last_state || changed {
            write_status(&state.0, &state.1, &fp);
            last_state = key;
        }
        if let Some(r) = &running {
            let mut slot = r.shared.slot.lock().unwrap_or_else(|e| e.into_inner());
            expire_session(&mut slot);
        }
        // Wake on a control datagram, else now and then to notice the
        // LocalSend app, edited settings and idle sessions.
        let wait = if settings.enabled { 15 } else { 60 };
        let _ = sock.set_read_timeout(Some(Duration::from_secs(wait)));
        let mut buf = [0u8; 32];
        if let Ok(n) = sock.recv(&mut buf) {
            if &buf[..n] == b"announce" {
                if let Some(r) = &running {
                    announce_burst(r.shared.clone());
                }
            }
        }
        let now_stamp = settings_stamp();
        if now_stamp != stamp {
            stamp = now_stamp;
        }
    }
}
fn bind_control() -> Result<UnixDatagram, String> {
    use std::os::unix::fs::FileTypeExt;
    let path = control_path();
    private_dir(&runtime_dir())?;
    if let Ok(meta) = fs::symlink_metadata(&path) {
        if meta.file_type().is_socket() {
            let _ = fs::remove_file(&path);
        }
    }
    let sock = UnixDatagram::bind(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    private_file(&path)?;
    Ok(sock)
}
/// Send a control datagram; false when no service is listening.
fn control(msg: &str) -> bool {
    UnixDatagram::unbound()
        .and_then(|s| s.send_to(msg.as_bytes(), control_path()))
        .is_ok()
}

// ── Sending ───────────────────────────────────────────────────────────────

/// Devices seen recently: from the running service, or by a short
/// discovery of our own when no service runs (or `scan` asks for one).
pub(crate) fn discover(wait: Duration, scan: bool) -> Result<Vec<Device>, String> {
    let fresh = |all: Vec<Device>| -> Vec<Device> {
        let now = now_secs();
        all.into_iter()
            .filter(|d| now.saturating_sub(d.seen) < DEVICE_FRESH_SECS)
            .collect()
    };
    if !scan {
        return Ok(fresh(read_devices()));
    }
    if control("announce") {
        thread::sleep(wait);
        return Ok(fresh(read_devices()));
    }
    let id = identity()?;
    let r = Running::start(id, load_settings(), false)?;
    thread::sleep(wait);
    r.stop();
    Ok(fresh(read_devices()))
}
fn find_device<'a>(devices: &'a [Device], target: &str) -> Result<&'a Device, String> {
    let t = target.trim().to_lowercase();
    let exact: Vec<&Device> = devices
        .iter()
        .filter(|d| d.alias.to_lowercase() == t || d.fingerprint.eq_ignore_ascii_case(&t))
        .collect();
    if exact.len() == 1 {
        return Ok(exact[0]);
    }
    let partial: Vec<&Device> = devices
        .iter()
        .filter(|d| {
            d.alias.to_lowercase().contains(&t)
                || (t.len() >= 6 && d.fingerprint.to_lowercase().starts_with(&t))
                || d.ip == t
        })
        .collect();
    match partial.len() {
        1 => Ok(partial[0]),
        0 => Err(format!(
            "no LocalSend device called {target}; open LocalSend on it and try again (nirushare localsend devices --scan)"
        )),
        _ => Err(format!(
            "{target} matches several devices: {}",
            partial
                .iter()
                .map(|d| d.alias.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

/// One thing to send: a file on disk or text.
struct Outgoing {
    id: String,
    name: String,
    size: u64,
    mime: String,
    sha256: Option<String>,
    source: OutSource,
}
enum OutSource {
    Path(PathBuf),
    Bytes(Vec<u8>),
    Text(String),
}
pub(crate) fn mime_of(name: &str) -> &'static str {
    let ext = name
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "heic" => "image/heic",
        "heif" => "image/heif",
        "avif" => "image/avif",
        "svg" => "image/svg+xml",
        "bmp" => "image/bmp",
        "tif" | "tiff" => "image/tiff",
        "mp4" | "m4v" => "video/mp4",
        "mov" => "video/quicktime",
        "mkv" => "video/x-matroska",
        "webm" => "video/webm",
        "avi" => "video/x-msvideo",
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "flac" => "audio/flac",
        "ogg" | "oga" | "opus" => "audio/ogg",
        "wav" => "audio/wav",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "apk" => "application/vnd.android.package-archive",
        "txt" | "md" | "log" => "text/plain",
        "html" | "htm" => "text/html",
        "json" => "application/json",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "odt" => "application/vnd.oasis.opendocument.text",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        _ => "application/octet-stream",
    }
}
fn file_sha256(path: &Path) -> Option<String> {
    let mut f = fs::File::open(path).ok()?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = f.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Some(hex::encode(h.finalize()))
}
fn random_id() -> String {
    let mut b = [0u8; 8];
    rand::thread_rng().fill_bytes(&mut b);
    hex::encode(b)
}
/// Files and folders (recursively, keeping relative paths) to send.
fn collect(paths: &[PathBuf]) -> Result<Vec<Outgoing>, String> {
    let mut out = Vec::new();
    fn walk(base: &Path, rel: &Path, out: &mut Vec<Outgoing>) -> Result<(), String> {
        let path = base.join(rel);
        let meta = fs::metadata(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        if meta.is_dir() {
            let mut entries: Vec<_> = fs::read_dir(&path)
                .map_err(|e| format!("{}: {e}", path.display()))?
                .flatten()
                .collect();
            entries.sort_by_key(|e| e.file_name());
            for e in entries {
                walk(base, &rel.join(e.file_name()), out)?;
            }
            return Ok(());
        }
        if !meta.is_file() {
            return Ok(());
        }
        let name = rel.to_string_lossy().to_string();
        let mime = mime_of(&name).to_string();
        // Hashing a huge file takes long; the receiver checks it when given.
        let sha256 = if meta.len() <= 1024 * 1024 * 1024 {
            file_sha256(&path)
        } else {
            None
        };
        out.push(Outgoing {
            id: random_id(),
            name,
            size: meta.len(),
            mime,
            sha256,
            source: OutSource::Path(path),
        });
        if out.len() > MAX_FILES {
            return Err("too many files".into());
        }
        Ok(())
    }
    for p in paths {
        let p = fs::canonicalize(p).map_err(|e| format!("{}: {e}", p.display()))?;
        let base = p.parent().unwrap_or(Path::new("/")).to_path_buf();
        let rel = PathBuf::from(p.file_name().ok_or("cannot send /")?);
        walk(&base, &rel, &mut out)?;
    }
    if out.is_empty() {
        return Err("nothing to send".into());
    }
    Ok(out)
}

/// How a send ended, for the CLI and the notification.
#[derive(Debug, PartialEq)]
pub(crate) enum SendResult {
    Sent(usize),
    Delivered,
}

fn send_to(
    id: &Identity,
    device: &Device,
    items: &[Outgoing],
    pin: Option<&str>,
    progress: &mut dyn FnMut(u64, u64),
) -> Result<SendResult, String> {
    let alias = load_settings().alias();
    let mut files = serde_json::Map::new();
    for it in items {
        let mut f = serde_json::json!({
            "id": it.id,
            "fileName": it.name,
            "size": it.size,
            "fileType": it.mime,
        });
        if let Some(h) = &it.sha256 {
            f["sha256"] = h.clone().into();
        }
        if let OutSource::Text(t) = &it.source {
            f["preview"] = t.clone().into();
        }
        files.insert(it.id.clone(), f);
    }
    let body = serde_json::json!({
        "info": {
            "alias": alias,
            "version": PROTOCOL_VERSION,
            "deviceModel": DEVICE_MODEL,
            "deviceType": "desktop",
            "fingerprint": id.fingerprint,
            "port": port(),
            "protocol": "https",
            "download": false,
        },
        "files": files,
    });
    // The receiver may take a while to accept.
    let agent = agent_for(id, device, Duration::from_secs(300))?;
    let query: Vec<(&str, &str)> = pin.map(|p| vec![("pin", p)]).unwrap_or_default();
    let resp = agent
        .post(&url(device, "prepare-upload", &query))
        .set("Content-Type", "application/json")
        .send_string(&body.to_string());
    let resp = match resp {
        Ok(r) => r,
        Err(ureq::Error::Status(code, _)) => {
            return Err(match code {
                401 => "PIN required or wrong PIN (use --pin)".into(),
                403 => format!("{} declined", device.alias),
                409 => format!("{} is busy with another transfer", device.alias),
                429 => format!("{} refused: too many attempts", device.alias),
                c => format!("{} answered {c}", device.alias),
            })
        }
        Err(e) => return Err(format!("{}: {e}", device.alias)),
    };
    if resp.status() == 204 {
        return Ok(SendResult::Delivered);
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Prepared {
        session_id: String,
        files: HashMap<String, String>,
    }
    let prepared: Prepared = resp
        .into_json()
        .map_err(|e| format!("{}: unexpected answer: {e}", device.alias))?;
    let total: u64 = items
        .iter()
        .filter(|i| prepared.files.contains_key(&i.id))
        .map(|i| i.size)
        .sum();
    let mut done: u64 = 0;
    let mut sent = 0;
    let upload_agent = agent_for(id, device, Duration::from_secs(120))?;
    for it in items {
        let Some(token) = prepared.files.get(&it.id) else {
            continue;
        };
        let u = url(
            device,
            "upload",
            &[
                ("sessionId", &prepared.session_id),
                ("fileId", &it.id),
                ("token", token),
            ],
        );
        let req = upload_agent
            .post(&u)
            .set("Content-Type", "application/octet-stream")
            .set("Content-Length", &it.size.to_string());
        let result = match &it.source {
            OutSource::Path(p) => {
                let f = fs::File::open(p).map_err(|e| format!("{}: {e}", p.display()))?;
                let reader = Progress {
                    inner: f,
                    done: &mut done,
                    total,
                    report: progress,
                };
                req.send(reader)
            }
            OutSource::Bytes(b) => {
                let reader = Progress {
                    inner: std::io::Cursor::new(b.as_slice()),
                    done: &mut done,
                    total,
                    report: progress,
                };
                req.send(reader)
            }
            OutSource::Text(t) => req.send_bytes(t.as_bytes()),
        };
        if let Err(e) = result {
            let _ = agent
                .post(&url(
                    device,
                    "cancel",
                    &[("sessionId", &prepared.session_id)],
                ))
                .call();
            return Err(match e {
                ureq::Error::Status(code, _) => {
                    format!("{} refused {} ({code})", device.alias, it.name)
                }
                e => format!("sending {} broke off: {e}", it.name),
            });
        }
        sent += 1;
    }
    Ok(SendResult::Sent(sent))
}
struct Progress<'a, R: Read> {
    inner: R,
    done: &'a mut u64,
    total: u64,
    report: &'a mut dyn FnMut(u64, u64),
}
impl<R: Read> Read for Progress<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        *self.done += n as u64;
        (self.report)(*self.done, self.total);
        Ok(n)
    }
}

// ── CLI ───────────────────────────────────────────────────────────────────

const HELP: &str = "nirushare localsend: LocalSend compatibility (protocol v2)

  status [--json]              service state, name, fingerprint, settings
  on | off                     start or stop receiving (discoverable on the LAN)
  devices [--scan [SECS]] [--json]
                               devices seen; --scan announces and waits (default 3 s)
  announce                     let the running service announce itself (no wait)
  send [--to DEVICE] [--pin PIN] FILE|FOLDER...
  send [--to DEVICE] --text TEXT | --clipboard
                               send to a LocalSend device (name, IP or fingerprint)
  known [--json]               devices accepted without asking
  known add FINGERPRINT [NAME] | known remove NAME|FINGERPRINT
  set KEY VALUE                alias, accept (known|ask|known-only), pin, folder,
                               max_size_mb, https; empty value resets alias/pin/folder

Settings live in ~/.config/nirushare/localsend.toml (also in NIRU Settings).";

pub(crate) fn command(args: &[String]) -> Result<(), String> {
    let sub = args.first().map(String::as_str).unwrap_or("status");
    let rest = if args.is_empty() { &[][..] } else { &args[1..] };
    let json = rest.iter().any(|a| a == "--json");
    match sub {
        "help" | "--help" => {
            println!("{HELP}");
            Ok(())
        }
        "status" => status(json),
        "on" | "off" => {
            set_setting("enabled", sub)?;
            if !control("reload") && sub == "on" {
                start_service()?;
            }
            if sub == "on" {
                let s = load_settings();
                println!(
                    "LocalSend receiving is on as \"{}\" ({} devices go straight in, others ask). Files go to {}.",
                    s.alias(),
                    match s.accept_mode() {
                        AcceptMode::Known => "known",
                        AcceptMode::Ask => "no",
                        AcceptMode::KnownOnly => "only known",
                    },
                    s.folder().display()
                );
            } else {
                println!("LocalSend receiving is off.");
            }
            Ok(())
        }
        // After a settings change (NIRU Settings runs this): tell the
        // service, or start one when LocalSend is on and none runs.
        "reload" => {
            if !control("reload") && load_settings().enabled {
                start_service()?;
            }
            Ok(())
        }
        // Ask the running service to announce itself (returns at once);
        // devices that answer show up in `devices` a moment later.
        "announce" => {
            control("announce");
            Ok(())
        }
        "set" if rest.len() == 2 || rest.len() == 1 => {
            let value = rest.get(1).map(String::as_str).unwrap_or("");
            set_setting(&rest[0], value)?;
            control("reload");
            Ok(())
        }
        "devices" => {
            let mut scan = false;
            let mut wait = 3u64;
            let mut i = 0;
            while i < rest.len() {
                if rest[i] == "--scan" {
                    scan = true;
                    if let Some(n) = rest.get(i + 1).and_then(|s| s.parse::<u64>().ok()) {
                        wait = n.clamp(1, 30);
                        i += 1;
                    }
                }
                i += 1;
            }
            let devices = discover(Duration::from_secs(wait), scan)?;
            if json {
                let known = read_known();
                let v: Vec<serde_json::Value> = devices
                    .iter()
                    .map(|d| {
                        let mut v = serde_json::to_value(d).unwrap_or_default();
                        v["known"] = known.iter().any(|k| k.fingerprint == d.fingerprint).into();
                        v
                    })
                    .collect();
                println!(
                    "{}",
                    serde_json::to_string_pretty(&v).map_err(|e| e.to_string())?
                );
            } else if devices.is_empty() {
                println!("No LocalSend devices seen. Open LocalSend on the other device, then: nirushare localsend devices --scan");
            } else {
                let now = now_secs();
                for d in devices {
                    println!(
                        "{}  {}  {}:{}  seen {}",
                        d.alias,
                        if d.model.is_empty() {
                            &d.kind
                        } else {
                            &d.model
                        },
                        d.ip,
                        d.port,
                        super::ago(now, d.seen)
                    );
                }
            }
            Ok(())
        }
        "known" => known_command(rest, json),
        "send" => send_command(rest),
        other => Err(format!(
            "unknown localsend command: {other} (see nirushare localsend help)"
        )),
    }
}

fn start_service() -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let log = state_dir().join("serve.log");
    let out = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log)
        .map_err(|e| e.to_string())?;
    let err = out.try_clone().map_err(|e| e.to_string())?;
    Command::new(exe)
        .arg("serve")
        .stdin(std::process::Stdio::null())
        .stdout(out)
        .stderr(err)
        .spawn()
        .map_err(|e| format!("could not start nirushare serve: {e}"))?;
    Ok(())
}

fn status(json: bool) -> Result<(), String> {
    let s = load_settings();
    let st: serde_json::Value = fs::read(status_path())
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    let pid_alive = st
        .get("pid")
        .and_then(|p| p.as_u64())
        .is_some_and(|p| Path::new(&format!("/proc/{p}")).exists());
    let state = if !pid_alive {
        if s.enabled {
            "not running"
        } else {
            "off"
        }
    } else {
        st.get("state").and_then(|x| x.as_str()).unwrap_or("off")
    };
    let fingerprint = identity().map(|i| i.fingerprint).unwrap_or_default();
    let v = serde_json::json!({
        "enabled": s.enabled,
        "state": state,
        "detail": st.get("detail").and_then(|x| x.as_str()).unwrap_or(""),
        "alias": s.alias(),
        "accept": match s.accept_mode() {
            AcceptMode::Known => "known",
            AcceptMode::Ask => "ask",
            AcceptMode::KnownOnly => "known-only",
        },
        "pin": s.pin().is_some(),
        "folder": s.folder().display().to_string(),
        "https": s.https,
        "max_size_mb": s.max_size_mb,
        "port": PORT,
        "fingerprint": fingerprint,
        "known": read_known().len(),
    });
    if json {
        println!("{v}");
        return Ok(());
    }
    println!(
        "LocalSend: {state}{}",
        match v["detail"].as_str() {
            Some(d) if !d.is_empty() => format!(" ({d})"),
            _ => String::new(),
        }
    );
    println!("Name: {}", s.alias());
    println!(
        "Accept: {}{}",
        match s.accept_mode() {
            AcceptMode::Known => "known devices directly, ask for others",
            AcceptMode::Ask => "ask every time",
            AcceptMode::KnownOnly => "known devices only",
        },
        if s.pin().is_some() {
            " · PIN required"
        } else {
            ""
        }
    );
    println!("Folder: {}", s.folder().display());
    println!(
        "Port: TCP and UDP {PORT} ({})",
        if s.https { "HTTPS" } else { "HTTP" }
    );
    println!("Fingerprint: {fingerprint}");
    println!("Known devices: {}", read_known().len());
    if state == "not running" {
        println!("The NIRU Share service is not running; it starts with the NIRUWM session (or run: nirushare localsend on).");
    }
    Ok(())
}

fn known_command(rest: &[String], json: bool) -> Result<(), String> {
    match rest.first().map(String::as_str) {
        None | Some("--json") | Some("list") => {
            let list = read_known();
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&list).map_err(|e| e.to_string())?
                );
            } else if list.is_empty() {
                println!("No known LocalSend devices. Choose \"Always accept\" when one sends, or: nirushare localsend known add FINGERPRINT NAME");
            } else {
                for k in list {
                    println!("{}  {}", k.alias, k.fingerprint);
                }
            }
            Ok(())
        }
        Some("add") if rest.len() >= 2 => {
            let name = rest.get(2).cloned().unwrap_or_default();
            add_known(&rest[1], &name)
        }
        Some("remove") if rest.len() == 2 => {
            let _guard = KNOWN_FILE.lock().unwrap_or_else(|e| e.into_inner());
            let t = rest[1].to_lowercase();
            let mut list = read_known();
            let before = list.len();
            list.retain(|k| k.alias.to_lowercase() != t && !k.fingerprint.eq_ignore_ascii_case(&t));
            if list.len() == before {
                return Err(format!("no known device {}", rest[1]));
            }
            write_known(&list)
        }
        _ => Err("usage: nirushare localsend known [add FINGERPRINT [NAME] | remove NAME]".into()),
    }
}

fn send_command(args: &[String]) -> Result<(), String> {
    use std::io::IsTerminal;
    let mut to = None;
    let mut pin = None;
    let mut text = None;
    let mut clipboard = false;
    let mut paths = Vec::new();
    let mut wait = 3u64;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--to" if i + 1 < args.len() => {
                to = Some(args[i + 1].clone());
                i += 1;
            }
            "--pin" if i + 1 < args.len() => {
                pin = Some(args[i + 1].clone());
                i += 1;
            }
            "--text" if i + 1 < args.len() => {
                text = Some(args[i + 1].clone());
                i += 1;
            }
            "--wait" if i + 1 < args.len() => {
                wait = args[i + 1]
                    .parse::<u64>()
                    .map_err(|_| "--wait takes seconds")?
                    .clamp(1, 30);
                i += 1;
            }
            "--clipboard" => clipboard = true,
            "--file" if i + 1 < args.len() => {
                paths.push(PathBuf::from(&args[i + 1]));
                i += 1;
            }
            a if !a.starts_with("--") => paths.push(PathBuf::from(a)),
            a => return Err(format!("unknown send option: {a}")),
        }
        i += 1;
    }
    let items: Vec<Outgoing> = if let Some(t) = text {
        vec![text_item(t)]
    } else if clipboard {
        let (kind, name, bytes) = read_clipboard()?;
        if kind == "text" {
            vec![text_item(String::from_utf8_lossy(&bytes).into_owned())]
        } else {
            let sha = Some(hex::encode(Sha256::digest(&bytes)));
            vec![Outgoing {
                id: random_id(),
                name: format!("clipboard-{}.png", now_secs()).replace("clipboard.png", &name),
                size: bytes.len() as u64,
                mime: "image/png".into(),
                sha256: sha,
                source: OutSource::Bytes(bytes),
            }]
        }
    } else {
        collect(&paths)?
    };
    let id = identity()?;
    let mut devices = discover(Duration::from_secs(wait), false)?;
    let pick = |devices: &[Device]| -> Result<Device, String> {
        match &to {
            Some(t) => find_device(devices, t).cloned(),
            None if devices.len() == 1 => Ok(devices[0].clone()),
            None if devices.is_empty() => {
                Err("no LocalSend device found; open LocalSend on the other device".into())
            }
            None => Err("several LocalSend devices: choose one with --to".into()),
        }
    };
    let device = match pick(&devices) {
        Ok(d) => d,
        Err(_) => {
            devices = discover(Duration::from_secs(wait), true)?;
            pick(&devices)?
        }
    };
    let tty = std::io::stderr().is_terminal();
    let what = if items.len() == 1 {
        items[0]
            .name
            .rsplit('/')
            .next()
            .unwrap_or("item")
            .to_string()
    } else {
        format!("{} files", items.len())
    };
    if tty {
        eprintln!(
            "Sending {what} to {}; waiting for it to accept…",
            device.alias
        );
    }
    let mut last_pct = 101;
    let mut report = |done: u64, total: u64| {
        if tty && total > 0 {
            let pct = done * 100 / total;
            if pct != last_pct {
                last_pct = pct;
                eprint!("\r{pct:3} %");
            }
        }
    };
    let result = send_to(&id, &device, &items, pin.as_deref(), &mut report);
    if tty {
        eprintln!();
    }
    match result {
        Ok(r) => {
            let line = match r {
                SendResult::Sent(n) if n < items.len() => {
                    format!("Sent {n} of {} files to {}", items.len(), device.alias)
                }
                _ => format!("Sent {what} to {}", device.alias),
            };
            if tty {
                println!("{line}");
            } else {
                notify_plain(&line, "LocalSend");
            }
            Ok(())
        }
        Err(e) => {
            if !tty {
                notify_plain("LocalSend: not sent", &e);
            }
            Err(e)
        }
    }
}
fn text_item(t: String) -> Outgoing {
    let sha = Some(hex::encode(Sha256::digest(t.as_bytes())));
    Outgoing {
        id: random_id(),
        name: format!("{}.txt", random_id()),
        size: t.len() as u64,
        mime: "text/plain".into(),
        sha256: sha,
        source: OutSource::Text(t),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_names_stay_below_the_folder() {
        assert_eq!(
            safe_relative("../../etc/passwd"),
            PathBuf::from("etc/passwd")
        );
        assert_eq!(
            safe_relative("/abs/file.txt"),
            PathBuf::from("abs/file.txt")
        );
        assert_eq!(safe_relative(".bashrc"), PathBuf::from("bashrc"));
        assert_eq!(safe_relative("a\\..\\b.png"), PathBuf::from("a/b.png"));
        assert_eq!(safe_relative(".."), PathBuf::from("file"));
        assert_eq!(safe_relative(""), PathBuf::from("file"));
        assert_eq!(safe_relative("ok\u{0}\n.jpg"), PathBuf::from("ok.jpg"));
        assert_eq!(
            safe_relative("Photos/IMG 1.jpg"),
            PathBuf::from("Photos/IMG 1.jpg")
        );
        let long = format!("{}.jpeg", "x".repeat(400));
        let r = safe_relative(&long);
        let s = r.to_string_lossy();
        assert!(s.len() <= 200 && s.ends_with(".jpeg"));
        let deep = (0..40).map(|i| i.to_string()).collect::<Vec<_>>().join("/");
        assert_eq!(safe_relative(&deep).components().count(), 17);
        for c in safe_relative("a/./../b/../../c").components() {
            assert!(matches!(c, std::path::Component::Normal(_)));
        }
    }

    #[test]
    fn sources_outside_the_lan_are_refused() {
        for ok in [
            "192.168.1.5",
            "10.0.0.2",
            "172.16.4.4",
            "169.254.1.1",
            "100.101.1.2",
            "127.0.0.1",
            "fe80::1",
            "fd00::5",
        ] {
            assert!(allowed_source(ok.parse().unwrap()), "{ok}");
        }
        for bad in [
            "8.8.8.8",
            "100.128.0.1",
            "172.32.0.1",
            "2001:db8::1",
            "::ffff:1.1.1.1",
        ] {
            assert!(!allowed_source(bad.parse().unwrap()), "{bad}");
        }
    }

    #[test]
    fn chunked_and_sized_bodies() {
        let req = |headers: Vec<(&str, &str)>, early: &[u8]| Request {
            method: "POST".into(),
            path: "/".into(),
            query: HashMap::new(),
            headers: headers
                .into_iter()
                .map(|(a, b)| (a.to_string(), b.to_string()))
                .collect(),
            early: early.to_vec(),
        };
        let mut rest: &[u8] = b"lo world";
        let r = req(vec![("Content-Length", "11")], b"hel");
        assert_eq!(
            Body::new(&mut rest, &r).unwrap().read_all(100).unwrap(),
            b"hello world"
        );
        let mut rest: &[u8] = b"5\r\nhello\r\n6;x=1\r\n world\r\n0\r\n\r\n";
        let r = req(vec![("Transfer-Encoding", "chunked")], b"");
        assert_eq!(
            Body::new(&mut rest, &r).unwrap().read_all(100).unwrap(),
            b"hello world"
        );
        let mut rest: &[u8] = b"";
        let r = req(vec![("Content-Length", "5")], b"abcde");
        assert_eq!(Body::new(&mut rest, &r).unwrap().read_all(3), Err(413));
    }

    #[test]
    fn settings_lines_are_replaced_in_place() {
        let dir = std::env::temp_dir().join(format!("nirushare-ls-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("localsend.toml");
        fs::write(&path, "# mine\nenabled = false\nalias = \"x\"\n").unwrap();
        set_setting_at(&path, "enabled", "on").unwrap();
        set_setting_at(&path, "accept", "known-only").unwrap();
        set_setting_at(&path, "alias", "Kitchen \"PC\"").unwrap();
        assert!(set_setting_at(&path, "accept", "everyone").is_err());
        assert!(set_setting_at(&path, "pin", "12 34").is_err());
        assert!(set_setting_at(&path, "colour", "red").is_err());
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("# mine\nenabled = true\n"), "{text}");
        let s = load_settings_at(&path);
        assert!(s.enabled);
        assert_eq!(s.accept_mode(), AcceptMode::KnownOnly);
        assert_eq!(s.alias(), "Kitchen \"PC\"");
        // Unknown accept values fall back to asking.
        fs::write(&path, "accept = \"everyone\"\nbogus = 1\n").unwrap();
        assert_eq!(load_settings_at(&path).accept_mode(), AcceptMode::Ask);
        assert!(!load_settings_at(&dir.join("missing.toml")).enabled);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unique_names_never_overwrite() {
        let dir = std::env::temp_dir().join(format!("nirushare-un-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("a.txt"), "1").unwrap();
        fs::write(dir.join("a (1).txt"), "1").unwrap();
        assert_eq!(unique_path(&dir.join("a.txt")), dir.join("a (2).txt"));
        assert_eq!(unique_path(&dir.join("b")), dir.join("b"));
        let _ = fs::remove_dir_all(&dir);
    }
}
