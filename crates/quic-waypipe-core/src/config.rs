use std::collections::HashMap;
use std::fs;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::control::{AudioMode, RemoteDesktopApp};
use crate::profile::ProfilePreset;

pub const APP_NAME: &str = "quic-waypipe";
pub const CONFIG_FILENAME: &str = "config.json";
pub const CONFIG_TMP_FILENAME: &str = "config.json.tmp";
pub const SERVER_CERTS_DIR_NAME: &str = "server";
pub const SERVER_CERT_FILENAME: &str = "server-cert.pem";
pub const SERVER_KEY_FILENAME: &str = "server-key.pem";
pub const CLIENT_CERT_FILENAME: &str = "client-cert.pem";
pub const CLIENT_KEY_FILENAME: &str = "client-key.pem";
pub const DESKTOP_DEVICE_ID_KEY: &str = "X-QuicWaypipe-DeviceId";
pub const DESKTOP_REMOTE_ID_KEY: &str = "X-QuicWaypipe-RemoteDesktopId";
pub const MAX_REMOTE_ICON_BYTES: usize = 2 * 1024 * 1024;
pub const ALLOWED_ICON_EXTENSIONS: &[&str] =
    &["svg", "png", "svgz", "webp", "xpm", "ico", "jpg", "jpeg"];

/// Check whether a lowercase/uppercase icon file extension is supported.
pub fn is_allowed_icon_ext(ext: &str) -> bool {
    ALLOWED_ICON_EXTENSIONS
        .iter()
        .any(|allowed| allowed.eq_ignore_ascii_case(ext))
}

/// Per-device QUIC transport/bridge options and default per-application (`waypipe` / audio) settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DeviceQuicOptions {
    pub profile: Option<ProfilePreset>,
    pub bulk_threshold_kb: Option<usize>,
    pub single_stream: bool,
    pub compress: Option<String>,
    pub video: Option<String>,
    pub no_gpu: bool,
    pub threads: Option<u32>,
    pub xwayland: bool,
    pub audio: AudioMode,
    pub audio_mic: bool,
    pub audio_bitrate_kbps: Option<u32>,
}

impl Default for DeviceQuicOptions {
    fn default() -> Self {
        Self {
            profile: Some(ProfilePreset::Wan),
            bulk_threshold_kb: None,
            single_stream: false,
            compress: None,
            video: None,
            no_gpu: false,
            threads: None,
            xwayland: true,
            audio: AudioMode::None,
            audio_mic: false,
            audio_bitrate_kbps: None,
        }
    }
}

/// Per-application `waypipe` and audio options stored for installed local `.desktop` launchers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppQuicOptions {
    pub compress: Option<String>,
    pub video: Option<String>,
    pub no_gpu: bool,
    pub threads: Option<u32>,
    pub xwayland: bool,
    pub audio: AudioMode,
    pub audio_mic: bool,
    pub audio_bitrate_kbps: Option<u32>,
}

impl Default for AppQuicOptions {
    fn default() -> Self {
        Self {
            compress: None,
            video: None,
            no_gpu: false,
            threads: None,
            xwayland: true,
            audio: AudioMode::None,
            audio_mic: false,
            audio_bitrate_kbps: None,
        }
    }
}

impl AppQuicOptions {
    /// Initialize per-application options using a paired device's defaults.
    pub fn from_device_defaults(dev: &DeviceQuicOptions) -> Self {
        Self {
            compress: None,
            video: None,
            no_gpu: dev.no_gpu,
            threads: None,
            xwayland: dev.xwayland,
            audio: dev.audio,
            audio_mic: dev.audio_mic,
            audio_bitrate_kbps: None,
        }
    }
}

/// Sanitize arbitrary identifiers for safe inclusion in `.desktop` file names and directory names.
pub fn sanitize_id(raw: &str) -> String {
    let mut sanitized: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if sanitized.is_empty() || sanitized.bytes().all(|b| b == b'.') {
        return "item".to_string();
    }
    while sanitized.contains("..") {
        sanitized = sanitized.replace("..", "_");
    }
    if sanitized.starts_with('.') {
        let non_dot = sanitized.trim_start_matches('.');
        let leading_dots = sanitized.len() - non_dot.len();
        sanitized = format!("{}{}", "_".repeat(leading_dots), non_dot);
    }
    sanitized
}

fn fallback_tmp_config_dir() -> PathBuf {
    #[cfg(unix)]
    {
        let euid = unsafe { libc::geteuid() };
        PathBuf::from("/tmp").join(format!("{APP_NAME}-{euid}"))
    }
    #[cfg(not(unix))]
    {
        PathBuf::from("/tmp").join(APP_NAME)
    }
}

/// Create `path` (and missing parent directories) and restrict its permissions to `0o700` on Unix.
pub fn create_private_dir_all(path: &Path) -> Result<()> {
    fs::create_dir_all(path)
        .with_context(|| format!("failed to create directory {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))
            .with_context(|| format!("failed to set 0o700 permissions on {}", path.display()))?;
    }
    Ok(())
}

/// Default local configuration directory (`~/.config/quic-waypipe`).
pub fn default_config_dir() -> PathBuf {
    if let Ok(xdg_cfg) = std::env::var("XDG_CONFIG_HOME") {
        if !xdg_cfg.trim().is_empty() {
            return PathBuf::from(xdg_cfg).join(APP_NAME);
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        if !home.trim().is_empty() {
            return PathBuf::from(home).join(".config").join(APP_NAME);
        }
    }
    fallback_tmp_config_dir()
}

/// Default remote server configuration directory (`$QWP_REMOTE_CONFIG_DIR` or `~/.config/quic-waypipe`).
pub fn default_server_config_dir() -> PathBuf {
    if let Ok(override_dir) = std::env::var("QWP_REMOTE_CONFIG_DIR") {
        if !override_dir.trim().is_empty() {
            return PathBuf::from(override_dir);
        }
    }
    default_config_dir()
}

/// Locally installed `.desktop` launcher configuration for a single remote application.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstalledAppConfig {
    pub app_id: String,
    pub app_name: String,
    pub desktop_file: PathBuf,
    #[serde(default)]
    pub icon_file: Option<PathBuf>,
    pub options: AppQuicOptions,
}

/// Persistent metadata and pinned mTLS state for a paired remote QUIC host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteDevice {
    pub id: String,
    pub name: String,
    pub host: String,
    pub quic_port: u16,
    pub ssh_user: String,
    pub ssh_port: u16,
    pub server_name: String,
    pub remote_bin: String,
    pub cert_dir: PathBuf,
    #[serde(default)]
    pub quic_options: DeviceQuicOptions,
    #[serde(default)]
    pub installed_apps: HashMap<String, InstalledAppConfig>,
    #[serde(default)]
    pub cached_remote_apps: Vec<RemoteDesktopApp>,
}

impl RemoteDevice {
    pub fn client_cert_path(&self) -> PathBuf {
        self.cert_dir.join(CLIENT_CERT_FILENAME)
    }

    pub fn client_key_path(&self) -> PathBuf {
        self.cert_dir.join(CLIENT_KEY_FILENAME)
    }

    pub fn server_ca_path(&self) -> PathBuf {
        self.cert_dir.join(SERVER_CERT_FILENAME)
    }

    pub fn server_cert_path(&self) -> PathBuf {
        self.cert_dir.join(SERVER_CERT_FILENAME)
    }

    pub fn server_key_path(&self) -> PathBuf {
        self.cert_dir.join(SERVER_KEY_FILENAME)
    }

    pub fn connect_addr(&self) -> Result<SocketAddr> {
        if let Ok(ip) = self.host.trim().parse::<IpAddr>() {
            return Ok(SocketAddr::new(ip, self.quic_port));
        }
        let target = format!("{}:{}", self.host.trim(), self.quic_port);
        let addrs: Vec<SocketAddr> = target
            .to_socket_addrs()
            .with_context(|| format!("failed resolving remote host '{target}'"))?
            .collect();
        if let Some(v4) = addrs.iter().find(|a| a.is_ipv4()) {
            return Ok(*v4);
        }
        addrs
            .into_iter()
            .next()
            .ok_or_else(|| anyhow!("no socket addresses resolved for '{target}'"))
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct DevicesConfigFile {
    pub devices: Vec<RemoteDevice>,
}

/// Resolve provisioned server mTLS certificate/key paths directly under `config_dir/server/`.
pub fn resolve_server_cert_paths(config_dir: &Path) -> Result<(PathBuf, PathBuf, PathBuf)> {
    let server_dir = config_dir.join(SERVER_CERTS_DIR_NAME);
    if !server_dir.is_dir() {
        bail!(
            "server certificate directory not found at {} (provision or reissue certificates from client GUI)",
            server_dir.display()
        );
    }

    let server_cert = server_dir.join(SERVER_CERT_FILENAME);
    let server_key = server_dir.join(SERVER_KEY_FILENAME);
    let client_cert = server_dir.join(CLIENT_CERT_FILENAME);
    for (label, path) in [
        ("server certificate", &server_cert),
        ("server private key", &server_key),
        ("pinned client certificate", &client_cert),
    ] {
        if !path.is_file() {
            bail!(
                "missing {label} at {} (provision or reissue certificates from client GUI)",
                path.display()
            );
        }
    }

    Ok((server_cert, server_key, client_cert))
}

/// Look up a paired client device in `config_dir/config.json` by ID or display name.
pub fn find_client_device(config_dir: &Path, device: &str) -> Result<RemoteDevice> {
    let raw = device.trim();
    if raw.is_empty() {
        bail!("device name or ID must not be empty");
    }
    let cfg_path = config_dir.join(CONFIG_FILENAME);
    if !cfg_path.exists() {
        bail!(
            "client configuration not found at {} (register a remote device first)",
            cfg_path.display()
        );
    }
    let content = fs::read_to_string(&cfg_path)
        .with_context(|| format!("failed to read {}", cfg_path.display()))?;
    let parsed: DevicesConfigFile = serde_json::from_str(&content)
        .with_context(|| format!("failed to parse {}", cfg_path.display()))?;

    if let Some(found) = parsed.devices.iter().find(|d| d.id == raw) {
        return Ok(found.clone());
    }
    let name_matches: Vec<&RemoteDevice> =
        parsed.devices.iter().filter(|d| d.name == raw).collect();
    if name_matches.len() == 1 {
        return Ok(name_matches[0].clone());
    }
    if name_matches.len() > 1 {
        let ids: Vec<&str> = name_matches.iter().map(|d| d.id.as_str()).collect();
        bail!(
            "multiple devices share display name '{raw}' (use explicit device ID: {})",
            ids.join(", ")
        );
    }
    let sanitized_lower = sanitize_id(&raw.to_lowercase());
    if let Some(found) = parsed.devices.iter().find(|d| d.id == sanitized_lower) {
        return Ok(found.clone());
    }

    let available: Vec<String> = parsed
        .devices
        .iter()
        .map(|d| format!("{} ({})", d.id, d.name))
        .collect();
    if available.is_empty() {
        bail!(
            "device '{raw}' not found (no devices registered in {})",
            cfg_path.display()
        );
    } else {
        bail!(
            "device '{raw}' not found in {} (registered: {})",
            cfg_path.display(),
            available.join(", ")
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_quic_options_serde_uses_struct_default() {
        let dev: DeviceQuicOptions = serde_json::from_str("{}").unwrap();
        assert_eq!(dev, DeviceQuicOptions::default());
        assert_eq!(dev.profile, Some(ProfilePreset::Wan));
        assert!(dev.xwayland);
        assert!(!dev.no_gpu);
        assert_eq!(dev.audio, AudioMode::None);
        assert!(!dev.audio_mic);

        let app: AppQuicOptions = serde_json::from_str("{}").unwrap();
        assert_eq!(app, AppQuicOptions::default());
        assert!(app.xwayland);
        assert!(!app.no_gpu);
        assert_eq!(app.audio, AudioMode::None);
        assert!(!app.audio_mic);

        let custom_dev = DeviceQuicOptions {
            no_gpu: true,
            xwayland: false,
            audio: AudioMode::Opus,
            audio_mic: true,
            ..Default::default()
        };
        let from_dev = AppQuicOptions::from_device_defaults(&custom_dev);
        assert!(from_dev.no_gpu);
        assert!(!from_dev.xwayland);
        assert_eq!(from_dev.audio, AudioMode::Opus);
        assert!(from_dev.audio_mic);
    }

    #[test]
    fn test_sanitize_id_blocks_dot_segments_and_traversal() {
        assert_eq!(sanitize_id(""), "item");
        assert_eq!(sanitize_id("."), "item");
        assert_eq!(sanitize_id(".."), "item");
        assert_eq!(sanitize_id("..."), "item");
        assert_eq!(sanitize_id(".hidden"), "_hidden");
        assert_eq!(sanitize_id("a..b"), "a_b");
        assert_eq!(sanitize_id("../etc/passwd"), "__etc_passwd");
        assert_eq!(sanitize_id("org.gnome.TextEditor"), "org.gnome.TextEditor");
    }

    #[test]
    fn test_fallback_tmp_config_dir_is_uid_scoped_on_unix() {
        let dir = fallback_tmp_config_dir();
        let name = dir.file_name().unwrap().to_string_lossy();
        #[cfg(unix)]
        {
            let euid = unsafe { libc::geteuid() };
            assert_eq!(name, format!("{APP_NAME}-{euid}"));
        }
        #[cfg(not(unix))]
        assert_eq!(name, APP_NAME);
    }
}
