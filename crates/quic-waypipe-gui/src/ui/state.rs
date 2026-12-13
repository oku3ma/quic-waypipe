use std::borrow::Cow;
use std::collections::VecDeque;
use std::fmt;
use std::path::Path;

use rust_i18n::t;

use quic_waypipe_core::config::{AppQuicOptions, DeviceQuicOptions, RemoteDevice};
use quic_waypipe_core::control::{AudioMode, RemoteDesktopApp};
use quic_waypipe_core::profile::{NetworkProfile, ProfilePreset};
use crate::device_manager::{AddDeviceRequest, SshAuth};

pub const DEFAULT_LEFT_WIDTH: f32 = 280.0;
pub const DEFAULT_CENTER_WIDTH: f32 = 340.0;
pub const MIN_LEFT_WIDTH: f32 = 250.0;
pub const MIN_CENTER_WIDTH: f32 = 300.0;
pub const MIN_RIGHT_WIDTH: f32 = 420.0;

pub const ID_HEADER_MENU_BTN: &str = "header_menu_btn";
pub const ID_DEVICE_LIST_ACTIVE: &str = "device_list_active";
pub const ID_DEVICE_SCROLL: &str = "device_scroll";
pub const ID_APP_LIST_ACTIVE: &str = "app_list_active";
pub const ID_APP_SCROLL: &str = "app_scroll";
pub const ID_ABOUT_CLOSE_BTN: &str = "about_close_btn";

pub const ID_APP_SEARCH: &str = "app_search";
pub const ID_APP_COMPRESS: &str = "app_compress";
pub const ID_APP_VIDEO: &str = "app_video";
pub const ID_APP_THREADS: &str = "app_threads";
pub const ID_APP_AUDIO_BITRATE: &str = "app_audio_bitrate";
pub const ID_LOG_EDITOR: &str = "log_editor";

pub const ID_ADD_DEV_NAME: &str = "add_dev_name";
pub const ID_ADD_DEV_HOST: &str = "add_dev_host";
pub const ID_ADD_DEV_QUIC_PORT: &str = "add_dev_quic_port";
pub const ID_ADD_DEV_SSH_USER: &str = "add_dev_ssh_user";
pub const ID_ADD_DEV_SSH_PORT: &str = "add_dev_ssh_port";
pub const ID_ADD_DEV_SSH_PASSWORD: &str = "add_dev_ssh_password";
pub const ID_ADD_DEV_REMOTE_BIN: &str = "add_dev_remote_bin";

pub const ID_SSH_ACTION_PASSWORD: &str = "ssh_action_password";

pub const ID_DEV_SET_REMOTE_BIN: &str = "dev_set_remote_bin";
pub const ID_DEV_SET_BULK: &str = "dev_set_bulk";
pub const ID_DEV_SET_COMPRESS: &str = "dev_set_compress";
pub const ID_DEV_SET_VIDEO: &str = "dev_set_video";
pub const ID_DEV_SET_THREADS: &str = "dev_set_threads";
pub const ID_DEV_SET_AUDIO_BITRATE: &str = "dev_set_audio_bitrate";

pub const ID_BENCH_FPS: &str = "bench_fps";
pub const ID_BENCH_DURATION: &str = "bench_duration";
pub const ID_BENCH_COMPRESS: &str = "bench_compress";
pub const ID_BENCH_VIDEO: &str = "bench_video";
pub const ID_BENCH_THREADS: &str = "bench_threads";

/// Compute the next focusable index when pressing Tab (`shift = false`) or Shift+Tab (`shift = true`).
pub fn next_focus_index(len: usize, current: Option<usize>, shift: bool) -> Option<usize> {
    if len == 0 {
        return None;
    }
    if shift {
        Some(match current {
            Some(0) | None => len - 1,
            Some(i) => i - 1,
        })
    } else {
        Some(match current {
            None => 0,
            Some(i) => (i + 1) % len,
        })
    }
}

/// Compute the next index for list / option arrow-key navigation without wrapping around.
pub fn clamped_step_index(len: usize, current: Option<usize>, prev: bool) -> Option<usize> {
    if len == 0 {
        return None;
    }
    if prev {
        Some(match current {
            None => len - 1,
            Some(i) => i.saturating_sub(1),
        })
    } else {
        Some(match current {
            None => 0,
            Some(i) => (i + 1).min(len - 1),
        })
    }
}

const AUDIO_MODES: [AudioMode; 3] = [AudioMode::None, AudioMode::Pulse, AudioMode::Opus];

/// Step `AudioMode` up (`prev = true`) or down (`prev = false`) without wrapping.
pub fn step_audio_mode(current: AudioMode, prev: bool) -> AudioMode {
    let idx = AUDIO_MODES.iter().position(|&m| m == current);
    clamped_step_index(AUDIO_MODES.len(), idx, prev)
        .map(|i| AUDIO_MODES[i])
        .unwrap_or(current)
}

/// Cycle `AudioMode` forward when activating a focused `pick_list` via Space/Enter.
pub fn cycle_audio_mode(current: AudioMode) -> AudioMode {
    let idx = AUDIO_MODES.iter().position(|&m| m == current);
    next_focus_index(AUDIO_MODES.len(), idx, false)
        .map(|i| AUDIO_MODES[i])
        .unwrap_or(current)
}

const PROFILE_PRESETS: [ProfilePreset; 3] = [
    ProfilePreset::Lan,
    ProfilePreset::Wan,
    ProfilePreset::Slow,
];

/// Step `ProfilePreset` up (`prev = true`) or down (`prev = false`) without wrapping.
pub fn step_profile_preset(current: ProfilePreset, prev: bool) -> ProfilePreset {
    let idx = PROFILE_PRESETS.iter().position(|&p| p == current);
    clamped_step_index(PROFILE_PRESETS.len(), idx, prev)
        .map(|i| PROFILE_PRESETS[i])
        .unwrap_or(current)
}

/// Cycle `ProfilePreset` forward when activating a focused `pick_list` via Space/Enter.
pub fn cycle_profile_preset(current: ProfilePreset) -> ProfilePreset {
    let idx = PROFILE_PRESETS.iter().position(|&p| p == current);
    next_focus_index(PROFILE_PRESETS.len(), idx, false)
        .map(|i| PROFILE_PRESETS[i])
        .unwrap_or(current)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppInstallFilter {
    All,
    InstalledOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SplitterKind {
    Left,
    Center,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SshDialogAction {
    StartServer,
    ReissueCerts,
    RemoveDevice,
}

pub fn local_time_hms() -> String {
    chrono::Local::now().format("%H:%M:%S").to_string()
}

pub fn matches_app_filter(
    app: &RemoteDesktopApp,
    is_installed: bool,
    query: &str,
    filter: AppInstallFilter,
) -> bool {
    if filter == AppInstallFilter::InstalledOnly && !is_installed {
        return false;
    }
    let normalized = query.trim().to_lowercase();
    if normalized.is_empty() {
        return true;
    }
    app.name.to_lowercase().contains(&normalized)
        || app.id.to_lowercase().contains(&normalized)
        || app.exec.to_lowercase().contains(&normalized)
}

pub fn profile_default_placeholders(
    preset: ProfilePreset,
) -> (String, String, String, String, String) {
    let p = NetworkProfile::from_preset(preset);
    let compress = p.waypipe.compress;
    let video = p.waypipe.video.unwrap_or_else(|| "none".to_string());
    let threads = p
        .waypipe
        .threads
        .map(|v| v.to_string())
        .unwrap_or_else(|| "0".to_string());
    let bulk_kb = p.bridge.bulk_threshold_kb.to_string();
    let audio_kbps = p.audio.bitrate_kbps.to_string();
    (compress, video, threads, bulk_kb, audio_kbps)
}

/// Effective placeholder strings (`compress`, `video`, `threads`, `audio_bitrate_kbps`) for the
/// right-pane App Launch Options, falling back from Device Settings ("App Defaults") to Profile defaults.
pub fn effective_app_default_placeholders(dev: &RemoteDevice) -> (String, String, String, String) {
    let preset = dev.quic_options.profile.unwrap_or(ProfilePreset::Wan);
    let (prof_compress, prof_video, prof_threads, _, prof_bitrate) =
        profile_default_placeholders(preset);

    let compress = dev
        .quic_options
        .compress
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .unwrap_or(prof_compress);

    let video = dev
        .quic_options
        .video
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .unwrap_or(prof_video);

    let threads = dev
        .quic_options
        .threads
        .map(|v| v.to_string())
        .unwrap_or(prof_threads);

    let audio_bitrate = dev
        .quic_options
        .audio_bitrate_kbps
        .map(|v| v.to_string())
        .unwrap_or(prof_bitrate);

    (compress, video, threads, audio_bitrate)
}

pub fn clamp_pane_widths(left: f32, center: f32, window_width: f32) -> (f32, f32) {
    if window_width <= 0.0 {
        return (left.max(MIN_LEFT_WIDTH), center.max(MIN_CENTER_WIDTH));
    }
    let splitter_overhead = 12.0;
    let max_left = (window_width - MIN_CENTER_WIDTH - MIN_RIGHT_WIDTH - splitter_overhead)
        .max(MIN_LEFT_WIDTH);
    let clamped_left = left.clamp(MIN_LEFT_WIDTH, max_left);
    let max_center = (window_width - clamped_left - MIN_RIGHT_WIDTH - splitter_overhead)
        .max(MIN_CENTER_WIDTH);
    let clamped_center = center.clamp(MIN_CENTER_WIDTH, max_center);
    (clamped_left, clamped_center)
}

pub struct LogStore {
    max_entries: usize,
    entries: VecDeque<String>,
    error_count: usize,
}

impl LogStore {
    pub fn new(max_entries: usize) -> Self {
        Self {
            max_entries: max_entries.max(1),
            entries: VecDeque::new(),
            error_count: 0,
        }
    }

    fn push_entry(&mut self, line: String) {
        if self.entries.len() >= self.max_entries {
            self.entries.pop_front();
        }
        self.entries.push_back(line);
    }

    pub fn push_info(&mut self, ts: &str, msg: &str) {
        self.push_entry(format!("[{ts}] [INFO]  {msg}"));
    }

    pub fn push_warn(&mut self, ts: &str, title: &str, detail: &str) {
        let detail_clean = detail.trim_matches(|c| c == '\r' || c == '\n');
        let entry = if detail_clean.trim().is_empty() {
            format!("[{ts}] [WARN]  {title}")
        } else {
            format!("[{ts}] [WARN]  {title}\n{detail_clean}")
        };
        self.push_entry(entry);
    }

    pub fn push_error(&mut self, ts: &str, title: &str, detail: &str) {
        let detail_clean = detail.trim_matches(|c| c == '\r' || c == '\n');
        let entry = if detail_clean.trim().is_empty() {
            format!("[{ts}] [ERROR] {title}")
        } else {
            format!("[{ts}] [ERROR] {title}\n{detail_clean}")
        };
        self.error_count += 1;
        self.push_entry(entry);
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.error_count = 0;
    }

    pub fn render_text(&self) -> String {
        let mut out = String::new();
        for (idx, line) in self.entries.iter().enumerate() {
            if idx > 0 {
                out.push('\n');
            }
            out.push_str(line);
        }
        out
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    pub fn error_count(&self) -> usize {
        self.error_count
    }
}

/// Choice wrapper for audio mode `pick_list`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioChoice {
    pub mode: AudioMode,
    pub label: Cow<'static, str>,
}

impl fmt::Display for AudioChoice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.label)
    }
}

impl AudioChoice {
    pub fn options(loc: &'static str) -> Vec<Self> {
        vec![
            Self {
                mode: AudioMode::None,
                label: t!("options.opt_audio_none", locale = loc),
            },
            Self {
                mode: AudioMode::Pulse,
                label: t!("options.opt_audio_pulse", locale = loc),
            },
            Self {
                mode: AudioMode::Opus,
                label: t!("options.opt_audio_opus", locale = loc),
            },
        ]
    }

    pub fn from_mode(mode: AudioMode, loc: &'static str) -> Self {
        let label = match mode {
            AudioMode::None => t!("options.opt_audio_none", locale = loc),
            AudioMode::Pulse => t!("options.opt_audio_pulse", locale = loc),
            AudioMode::Opus => t!("options.opt_audio_opus", locale = loc),
        };
        Self { mode, label }
    }
}

/// Choice wrapper for device network profile `pick_list`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileChoice {
    pub preset: ProfilePreset,
    pub label: Cow<'static, str>,
}

impl fmt::Display for ProfileChoice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.label)
    }
}

impl ProfileChoice {
    pub fn options(loc: &'static str) -> Vec<Self> {
        vec![
            Self {
                preset: ProfilePreset::Lan,
                label: t!("device_settings.opt_profile_lan", locale = loc),
            },
            Self {
                preset: ProfilePreset::Wan,
                label: t!("device_settings.opt_profile_wan", locale = loc),
            },
            Self {
                preset: ProfilePreset::Slow,
                label: t!("device_settings.opt_profile_slow", locale = loc),
            },
        ]
    }

    pub fn from_preset(preset: ProfilePreset, loc: &'static str) -> Self {
        let label = match preset {
            ProfilePreset::Lan => t!("device_settings.opt_profile_lan", locale = loc),
            ProfilePreset::Wan => t!("device_settings.opt_profile_wan", locale = loc),
            ProfilePreset::Slow => t!("device_settings.opt_profile_slow", locale = loc),
        };
        Self { preset, label }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppLaunchFormState {
    pub compress: String,
    pub video: String,
    pub no_gpu: bool,
    pub threads: String,
    pub xwayland: bool,
    pub audio: AudioMode,
    pub audio_mic: bool,
    pub audio_bitrate_kbps: String,
}

impl AppLaunchFormState {
    pub fn from_device_and_app(dev: &RemoteDevice, app_id: &str) -> Self {
        let opts = dev
            .installed_apps
            .get(app_id)
            .map(|c| c.options.clone())
            .unwrap_or_else(|| AppQuicOptions::from_device_defaults(&dev.quic_options));
        Self {
            compress: opts.compress.unwrap_or_default(),
            video: opts.video.unwrap_or_default(),
            no_gpu: opts.no_gpu,
            threads: opts.threads.map(|v| v.to_string()).unwrap_or_default(),
            xwayland: opts.xwayland,
            audio: opts.audio,
            audio_mic: opts.audio_mic,
            audio_bitrate_kbps: opts
                .audio_bitrate_kbps
                .map(|v| v.to_string())
                .unwrap_or_default(),
        }
    }

    pub fn to_options(&self, loc: &'static str) -> Result<AppQuicOptions, String> {
        let compress = {
            let s = self.compress.trim();
            if s.is_empty() {
                None
            } else {
                Some(s.to_string())
            }
        };
        let video = {
            let s = self.video.trim();
            if s.is_empty() {
                None
            } else {
                Some(s.to_string())
            }
        };
        let threads = {
            let raw = self.threads.trim();
            if raw.is_empty() {
                None
            } else {
                Some(
                    raw.parse::<u32>()
                        .map_err(|_| t!("error.invalid_threads", locale = loc, raw = raw).into_owned())?,
                )
            }
        };
        let bitrate_raw = self.audio_bitrate_kbps.trim();
        let audio_bitrate_kbps = if bitrate_raw.is_empty() {
            None
        } else {
            Some(
                bitrate_raw
                    .parse::<u32>()
                    .map_err(|_| t!("error.invalid_bitrate", locale = loc, raw = bitrate_raw).into_owned())?,
            )
        };

        Ok(AppQuicOptions {
            compress,
            video,
            no_gpu: self.no_gpu,
            threads,
            xwayland: self.xwayland,
            audio: self.audio,
            audio_mic: self.audio_mic,
            audio_bitrate_kbps,
        })
    }
}

#[derive(Debug, Clone)]
pub struct AddDeviceForm {
    pub name: String,
    pub host: String,
    pub quic_port: String,
    pub ssh_user: String,
    pub ssh_port: String,
    pub ssh_password: String,
    pub remote_bin: String,
    pub error: Option<String>,
}

impl Default for AddDeviceForm {
    fn default() -> Self {
        Self {
            name: String::new(),
            host: String::new(),
            quic_port: "4433".to_string(),
            ssh_user: String::new(),
            ssh_port: "22".to_string(),
            ssh_password: String::new(),
            remote_bin: "quic-waypipe-server".to_string(),
            error: None,
        }
    }
}

impl AddDeviceForm {
    pub fn validate(&self, loc: &'static str) -> Result<(AddDeviceRequest, SshAuth), String> {
        let quic_port: u16 = self
            .quic_port
            .trim()
            .parse()
            .map_err(|_| t!("error.invalid_quic_port", locale = loc).into_owned())?;
        let ssh_port: u16 = self
            .ssh_port
            .trim()
            .parse()
            .map_err(|_| t!("error.invalid_ssh_port", locale = loc).into_owned())?;

        let remote_bin_raw = self.remote_bin.trim();
        let password_raw = self.ssh_password.trim();
        let host = self.host.trim().to_string();
        let ssh_user = self.ssh_user.trim().to_string();
        crate::device_manager::validate_ssh_host_and_user(&host, &ssh_user)
            .map_err(|e| e.to_string())?;

        let req = AddDeviceRequest {
            name: self.name.trim().to_string(),
            host,
            quic_port,
            ssh_user,
            ssh_port,
            server_name: None,
            remote_bin: if remote_bin_raw.is_empty() {
                None
            } else {
                Some(remote_bin_raw.to_string())
            },
        };
        let auth = SshAuth {
            password: if password_raw.is_empty() {
                None
            } else {
                Some(password_raw.to_string())
            },
            ..Default::default()
        };
        Ok((req, auth))
    }
}

#[derive(Debug, Clone)]
pub struct SshActionForm {
    pub action: SshDialogAction,
    pub device_id: String,
    pub device_name: String,
    pub target_display: String,
    pub ssh_password: String,
    pub force_local_remove: bool,
    pub error: Option<String>,
}

impl SshActionForm {
    pub fn for_device(action: SshDialogAction, device: &RemoteDevice) -> Self {
        let target_display = format!("{}@{}", device.ssh_user, device.host);
        Self {
            action,
            device_id: device.id.clone(),
            device_name: device.name.clone(),
            target_display,
            ssh_password: String::new(),
            force_local_remove: false,
            error: None,
        }
    }

    pub fn to_auth(&self) -> SshAuth {
        let pw = self.ssh_password.trim();
        SshAuth {
            password: if pw.is_empty() {
                None
            } else {
                Some(pw.to_string())
            },
            ..Default::default()
        }
    }
}

#[derive(Debug, Clone)]
pub struct DeviceSettingsForm {
    pub device_id: String,
    pub device_name: String,
    pub target_display: String,
    pub profile: ProfilePreset,
    pub bulk_threshold_kb: String,
    pub single_stream: bool,
    pub compress: String,
    pub video: String,
    pub no_gpu: bool,
    pub threads: String,
    pub xwayland: bool,
    pub audio: AudioMode,
    pub audio_mic: bool,
    pub audio_bitrate_kbps: String,
    pub remote_bin: String,
    pub error: Option<String>,
}

impl DeviceSettingsForm {
    pub fn from_device(device: &RemoteDevice) -> Self {
        let opts = &device.quic_options;
        let profile = opts.profile.unwrap_or(ProfilePreset::Wan);
        Self {
            device_id: device.id.clone(),
            device_name: device.name.clone(),
            target_display: format!("{}@{}", device.ssh_user, device.host),
            profile,
            bulk_threshold_kb: opts
                .bulk_threshold_kb
                .map(|v| v.to_string())
                .unwrap_or_default(),
            single_stream: opts.single_stream,
            compress: opts.compress.clone().unwrap_or_default(),
            video: opts.video.clone().unwrap_or_default(),
            no_gpu: opts.no_gpu,
            threads: opts.threads.map(|v| v.to_string()).unwrap_or_default(),
            xwayland: opts.xwayland,
            audio: opts.audio,
            audio_mic: opts.audio_mic,
            audio_bitrate_kbps: opts
                .audio_bitrate_kbps
                .map(|v| v.to_string())
                .unwrap_or_default(),
            remote_bin: device.remote_bin.clone(),
            error: None,
        }
    }

    pub fn validate(&self, loc: &'static str) -> Result<(DeviceQuicOptions, String), String> {
        let bulk_threshold_kb = {
            let raw = self.bulk_threshold_kb.trim();
            if raw.is_empty() {
                None
            } else {
                Some(
                    raw.parse::<usize>()
                        .map_err(|_| t!("error.invalid_bulk_kb", locale = loc, raw = raw).into_owned())?,
                )
            }
        };
        let compress = {
            let s = self.compress.trim();
            if s.is_empty() {
                None
            } else {
                Some(s.to_string())
            }
        };
        let video = {
            let s = self.video.trim();
            if s.is_empty() {
                None
            } else {
                Some(s.to_string())
            }
        };
        let threads = {
            let raw = self.threads.trim();
            if raw.is_empty() {
                None
            } else {
                Some(
                    raw.parse::<u32>()
                        .map_err(|_| t!("error.invalid_threads", locale = loc, raw = raw).into_owned())?,
                )
            }
        };
        let audio_bitrate_kbps = {
            let raw = self.audio_bitrate_kbps.trim();
            if raw.is_empty() {
                None
            } else {
                Some(
                    raw.parse::<u32>()
                        .map_err(|_| t!("error.invalid_bitrate", locale = loc, raw = raw).into_owned())?,
                )
            }
        };
        Ok((
            DeviceQuicOptions {
                profile: Some(self.profile),
                bulk_threshold_kb,
                single_stream: self.single_stream,
                compress,
                video,
                no_gpu: self.no_gpu,
                threads,
                xwayland: self.xwayland,
                audio: self.audio,
                audio_mic: self.audio_mic,
                audio_bitrate_kbps,
            },
            self.remote_bin.trim().to_string(),
        ))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientLogLevel {
    Warn,
    Error,
}

/// Parse a structured important log line emitted by `quic-waypipe-client` on stderr.
///
/// Format: `[QWP_LOG:ERROR][source] message` or `[QWP_LOG:WARN][source] message`.
/// Normal `INFO` / `DEBUG` tracing output and unrelated lines return `None`.
pub fn parse_important_client_log_line(line: &str) -> Option<(ClientLogLevel, String, String)> {
    let trimmed = line.trim();
    let (level, rest) = if let Some(after) = trimmed.strip_prefix("[QWP_LOG:ERROR]") {
        (ClientLogLevel::Error, after)
    } else if let Some(after) = trimmed.strip_prefix("[QWP_LOG:WARN]") {
        (ClientLogLevel::Warn, after)
    } else {
        return None;
    };

    let (source, msg) = if let Some(after_open) = rest.strip_prefix('[') {
        if let Some((src, tail)) = after_open.split_once(']') {
            let src = src.trim();
            let src = if src.is_empty() { "client" } else { src };
            (src.to_string(), tail.trim().to_string())
        } else {
            ("client".to_string(), rest.trim().to_string())
        }
    } else {
        ("client".to_string(), rest.trim().to_string())
    };

    if msg.is_empty() {
        return None;
    }
    Some((level, source, msg))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BenchBufferMode {
    DmabufXr24,
    DmabufAr24,
    Shm,
}

impl BenchBufferMode {
    pub fn cli_name(self) -> &'static str {
        match self {
            Self::DmabufXr24 => "dmabuf-xr24",
            Self::DmabufAr24 => "dmabuf-ar24",
            Self::Shm => "shm",
        }
    }

    pub fn is_dmabuf(self) -> bool {
        !matches!(self, Self::Shm)
    }
}

const BENCH_BUFFER_MODES: [BenchBufferMode; 3] = [
    BenchBufferMode::DmabufXr24,
    BenchBufferMode::DmabufAr24,
    BenchBufferMode::Shm,
];

pub fn step_bench_buffer_mode(current: BenchBufferMode, prev: bool) -> BenchBufferMode {
    let idx = BENCH_BUFFER_MODES.iter().position(|&m| m == current);
    clamped_step_index(BENCH_BUFFER_MODES.len(), idx, prev)
        .map(|i| BENCH_BUFFER_MODES[i])
        .unwrap_or(current)
}

pub fn cycle_bench_buffer_mode(current: BenchBufferMode) -> BenchBufferMode {
    let idx = BENCH_BUFFER_MODES.iter().position(|&m| m == current);
    next_focus_index(BENCH_BUFFER_MODES.len(), idx, false)
        .map(|i| BENCH_BUFFER_MODES[i])
        .unwrap_or(current)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BenchBufferModeChoice {
    pub mode: BenchBufferMode,
    pub label: Cow<'static, str>,
}

impl fmt::Display for BenchBufferModeChoice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.label)
    }
}

impl BenchBufferModeChoice {
    pub fn options(loc: &'static str) -> Vec<Self> {
        BENCH_BUFFER_MODES
            .iter()
            .map(|&mode| Self::from_mode(mode, loc))
            .collect()
    }

    pub fn from_mode(mode: BenchBufferMode, loc: &'static str) -> Self {
        let label = match mode {
            BenchBufferMode::DmabufXr24 => t!("bench_launch.opt_mode_xr24", locale = loc),
            BenchBufferMode::DmabufAr24 => t!("bench_launch.opt_mode_ar24", locale = loc),
            BenchBufferMode::Shm => t!("bench_launch.opt_mode_shm", locale = loc),
        };
        Self { mode, label }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BenchLoadPattern {
    Plasma,
    Entropy,
    Partial,
}

impl BenchLoadPattern {
    pub fn cli_name(self) -> &'static str {
        match self {
            Self::Plasma => "plasma",
            Self::Entropy => "entropy",
            Self::Partial => "partial",
        }
    }
}

const BENCH_LOAD_PATTERNS: [BenchLoadPattern; 3] = [
    BenchLoadPattern::Plasma,
    BenchLoadPattern::Entropy,
    BenchLoadPattern::Partial,
];

pub fn step_bench_load_pattern(current: BenchLoadPattern, prev: bool) -> BenchLoadPattern {
    let idx = BENCH_LOAD_PATTERNS.iter().position(|&p| p == current);
    clamped_step_index(BENCH_LOAD_PATTERNS.len(), idx, prev)
        .map(|i| BENCH_LOAD_PATTERNS[i])
        .unwrap_or(current)
}

pub fn cycle_bench_load_pattern(current: BenchLoadPattern) -> BenchLoadPattern {
    let idx = BENCH_LOAD_PATTERNS.iter().position(|&p| p == current);
    next_focus_index(BENCH_LOAD_PATTERNS.len(), idx, false)
        .map(|i| BENCH_LOAD_PATTERNS[i])
        .unwrap_or(current)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BenchLoadPatternChoice {
    pub pattern: BenchLoadPattern,
    pub label: Cow<'static, str>,
}

impl fmt::Display for BenchLoadPatternChoice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.label)
    }
}

impl BenchLoadPatternChoice {
    pub fn options(loc: &'static str) -> Vec<Self> {
        BENCH_LOAD_PATTERNS
            .iter()
            .map(|&pattern| Self::from_pattern(pattern, loc))
            .collect()
    }

    pub fn from_pattern(pattern: BenchLoadPattern, loc: &'static str) -> Self {
        let label = match pattern {
            BenchLoadPattern::Plasma => t!("bench_launch.opt_pattern_plasma", locale = loc),
            BenchLoadPattern::Entropy => t!("bench_launch.opt_pattern_entropy", locale = loc),
            BenchLoadPattern::Partial => t!("bench_launch.opt_pattern_partial", locale = loc),
        };
        Self { pattern, label }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BenchResolution {
    Svga800x600,
    Hd1280x720,
    Fhd1920x1080,
}

impl BenchResolution {
    pub fn cli_name(self) -> &'static str {
        match self {
            Self::Svga800x600 => "800x600",
            Self::Hd1280x720 => "1280x720",
            Self::Fhd1920x1080 => "1920x1080",
        }
    }
}

const BENCH_RESOLUTIONS: [BenchResolution; 3] = [
    BenchResolution::Svga800x600,
    BenchResolution::Hd1280x720,
    BenchResolution::Fhd1920x1080,
];

pub fn step_bench_resolution(current: BenchResolution, prev: bool) -> BenchResolution {
    let idx = BENCH_RESOLUTIONS.iter().position(|&r| r == current);
    clamped_step_index(BENCH_RESOLUTIONS.len(), idx, prev)
        .map(|i| BENCH_RESOLUTIONS[i])
        .unwrap_or(current)
}

pub fn cycle_bench_resolution(current: BenchResolution) -> BenchResolution {
    let idx = BENCH_RESOLUTIONS.iter().position(|&r| r == current);
    next_focus_index(BENCH_RESOLUTIONS.len(), idx, false)
        .map(|i| BENCH_RESOLUTIONS[i])
        .unwrap_or(current)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BenchResolutionChoice {
    pub resolution: BenchResolution,
    pub label: Cow<'static, str>,
}

impl fmt::Display for BenchResolutionChoice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.label)
    }
}

impl BenchResolutionChoice {
    pub fn options(loc: &'static str) -> Vec<Self> {
        BENCH_RESOLUTIONS
            .iter()
            .map(|&resolution| Self::from_resolution(resolution, loc))
            .collect()
    }

    pub fn from_resolution(resolution: BenchResolution, loc: &'static str) -> Self {
        let label = match resolution {
            BenchResolution::Svga800x600 => t!("bench_launch.opt_res_800x600", locale = loc),
            BenchResolution::Hd1280x720 => t!("bench_launch.opt_res_1280x720", locale = loc),
            BenchResolution::Fhd1920x1080 => t!("bench_launch.opt_res_1920x1080", locale = loc),
        };
        Self { resolution, label }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BenchPacingMode {
    Fixed,
    FrameCallback,
}

impl BenchPacingMode {
    pub fn cli_name(self) -> &'static str {
        match self {
            Self::Fixed => "fixed",
            Self::FrameCallback => "frame-callback",
        }
    }
}

const BENCH_PACING_MODES: [BenchPacingMode; 2] = [
    BenchPacingMode::Fixed,
    BenchPacingMode::FrameCallback,
];

pub fn step_bench_pacing_mode(current: BenchPacingMode, prev: bool) -> BenchPacingMode {
    let idx = BENCH_PACING_MODES.iter().position(|&p| p == current);
    clamped_step_index(BENCH_PACING_MODES.len(), idx, prev)
        .map(|i| BENCH_PACING_MODES[i])
        .unwrap_or(current)
}

pub fn cycle_bench_pacing_mode(current: BenchPacingMode) -> BenchPacingMode {
    let idx = BENCH_PACING_MODES.iter().position(|&p| p == current);
    next_focus_index(BENCH_PACING_MODES.len(), idx, false)
        .map(|i| BENCH_PACING_MODES[i])
        .unwrap_or(current)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BenchPacingModeChoice {
    pub pacing: BenchPacingMode,
    pub label: Cow<'static, str>,
}

impl fmt::Display for BenchPacingModeChoice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.label)
    }
}

impl BenchPacingModeChoice {
    pub fn options(loc: &'static str) -> Vec<Self> {
        BENCH_PACING_MODES
            .iter()
            .map(|&pacing| Self::from_pacing(pacing, loc))
            .collect()
    }

    pub fn from_pacing(pacing: BenchPacingMode, loc: &'static str) -> Self {
        let label = match pacing {
            BenchPacingMode::Fixed => t!("bench_launch.opt_pacing_fixed", locale = loc),
            BenchPacingMode::FrameCallback => t!("bench_launch.opt_pacing_frame_cb", locale = loc),
        };
        Self { pacing, label }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BenchOptions {
    pub mode: BenchBufferMode,
    pub pattern: BenchLoadPattern,
    pub resolution: BenchResolution,
    pub fps: u32,
    pub pacing: BenchPacingMode,
    pub duration_secs: Option<u64>,
    pub strict_mode: bool,
    pub show_graph: bool,
    pub show_hud_controls: bool,
}

impl Default for BenchOptions {
    fn default() -> Self {
        Self {
            mode: BenchBufferMode::DmabufXr24,
            pattern: BenchLoadPattern::Plasma,
            resolution: BenchResolution::Hd1280x720,
            fps: 60,
            pacing: BenchPacingMode::Fixed,
            duration_secs: None,
            strict_mode: false,
            show_graph: true,
            show_hud_controls: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BenchLaunchRequest {
    pub bench: BenchOptions,
    pub compress: Option<String>,
    pub video: Option<String>,
    pub no_gpu: bool,
    pub threads: Option<u32>,
}

#[derive(Debug, Clone)]
pub struct BenchLaunchForm {
    pub device_id: String,
    pub device_name: String,
    pub target_display: String,
    pub ph_compress: String,
    pub ph_video: String,
    pub ph_threads: String,
    pub mode: BenchBufferMode,
    pub pattern: BenchLoadPattern,
    pub resolution: BenchResolution,
    pub fps: String,
    pub pacing: BenchPacingMode,
    pub duration_secs: String,
    pub strict_mode: bool,
    pub show_graph: bool,
    pub show_hud_controls: bool,
    pub compress: String,
    pub video: String,
    pub no_gpu: bool,
    pub threads: String,
    pub error: Option<String>,
}

impl BenchLaunchForm {
    pub fn from_device(dev: &RemoteDevice, prev: Option<&BenchOptions>) -> Self {
        let base = prev.cloned().unwrap_or_default();
        let (ph_compress, ph_video, ph_threads, _) = effective_app_default_placeholders(dev);
        Self {
            device_id: dev.id.clone(),
            device_name: dev.name.clone(),
            target_display: format!("{}@{}", dev.ssh_user, dev.host),
            ph_compress,
            ph_video,
            ph_threads,
            mode: base.mode,
            pattern: base.pattern,
            resolution: base.resolution,
            fps: base.fps.to_string(),
            pacing: base.pacing,
            duration_secs: base
                .duration_secs
                .map(|v| v.to_string())
                .unwrap_or_default(),
            strict_mode: base.strict_mode,
            show_graph: base.show_graph,
            show_hud_controls: base.show_hud_controls,
            compress: String::new(),
            video: String::new(),
            no_gpu: dev.quic_options.no_gpu,
            threads: String::new(),
            error: None,
        }
    }

    pub fn validate(&self, loc: &'static str) -> Result<BenchLaunchRequest, String> {
        let fps_raw = self.fps.trim();
        let fps = if fps_raw.is_empty() {
            60
        } else {
            let parsed = fps_raw
                .parse::<u32>()
                .map_err(|_| t!("error.invalid_bench_fps", locale = loc, raw = fps_raw).into_owned())?;
            if !(1..=240).contains(&parsed) {
                return Err(t!("error.invalid_bench_fps", locale = loc, raw = fps_raw).into_owned());
            }
            parsed
        };

        let dur_raw = self.duration_secs.trim();
        let duration_secs = if dur_raw.is_empty() {
            None
        } else {
            let parsed = dur_raw
                .parse::<u64>()
                .map_err(|_| t!("error.invalid_bench_duration", locale = loc, raw = dur_raw).into_owned())?;
            if parsed == 0 {
                return Err(t!("error.invalid_bench_duration", locale = loc, raw = dur_raw).into_owned());
            }
            Some(parsed)
        };

        let compress = {
            let s = self.compress.trim();
            if s.is_empty() {
                None
            } else {
                Some(s.to_string())
            }
        };
        let video = {
            let s = self.video.trim();
            if s.is_empty() {
                None
            } else {
                Some(s.to_string())
            }
        };
        let threads = {
            let raw = self.threads.trim();
            if raw.is_empty() {
                None
            } else {
                Some(
                    raw.parse::<u32>()
                        .map_err(|_| t!("error.invalid_threads", locale = loc, raw = raw).into_owned())?,
                )
            }
        };

        Ok(BenchLaunchRequest {
            bench: BenchOptions {
                mode: self.mode,
                pattern: self.pattern,
                resolution: self.resolution,
                fps,
                pacing: self.pacing,
                duration_secs,
                strict_mode: self.strict_mode,
                show_graph: self.show_graph,
                show_hud_controls: self.show_hud_controls,
            },
            compress,
            video,
            no_gpu: self.no_gpu,
            threads,
        })
    }
}

/// Build CLI arguments for launching `quic-waypipe-bench` via `quic-waypipe-client`.
pub fn build_bench_cli_args(
    device_id: &str,
    config_dir_override: Option<&Path>,
    req: &BenchLaunchRequest,
) -> Vec<String> {
    let mut args = vec!["--device".to_string(), device_id.to_string()];
    if let Some(cfg_dir) = config_dir_override {
        args.push("--config-dir".to_string());
        args.push(cfg_dir.to_string_lossy().into_owned());
    }
    if let Some(ref compress) = req.compress {
        let trimmed = compress.trim();
        if !trimmed.is_empty() {
            args.push("--compress".to_string());
            args.push(trimmed.to_string());
        }
    }
    if let Some(ref video) = req.video {
        let trimmed = video.trim();
        if !trimmed.is_empty() {
            args.push("--video".to_string());
            args.push(trimmed.to_string());
        }
    }
    if req.no_gpu {
        args.push("--no-gpu".to_string());
    } else {
        args.push("--gpu".to_string());
    }
    if let Some(threads) = req.threads {
        args.push("--threads".to_string());
        args.push(threads.to_string());
    }
    args.push("--audio".to_string());
    args.push("none".to_string());
    args.push("--".to_string());
    args.push("quic-waypipe-bench".to_string());
    args.push("--mode".to_string());
    args.push(req.bench.mode.cli_name().to_string());
    if req.bench.strict_mode {
        args.push("--strict-mode".to_string());
    }
    args.push("--pattern".to_string());
    args.push(req.bench.pattern.cli_name().to_string());
    args.push("--resolution".to_string());
    args.push(req.bench.resolution.cli_name().to_string());
    args.push("--fps".to_string());
    args.push(req.bench.fps.to_string());
    args.push("--pacing".to_string());
    args.push(req.bench.pacing.cli_name().to_string());
    if let Some(dur) = req.bench.duration_secs {
        args.push("--duration".to_string());
        args.push(dur.to_string());
    }
    if !req.bench.show_graph {
        args.push("--no-graph".to_string());
    }
    if !req.bench.show_hud_controls {
        args.push("--no-hud-controls".to_string());
    }
    args
}

/// Check device/form settings for known contradictions before launching `quic-waypipe-bench`.
pub fn check_bench_device_config_warnings(
    dev: &RemoteDevice,
    req: &BenchLaunchRequest,
    loc: &'static str,
) -> Vec<String> {
    let mut warnings = Vec::new();
    let explicit_video = req
        .video
        .as_deref()
        .or(dev.quic_options.video.as_deref())
        .map(str::trim)
        .filter(|v| !v.is_empty() && !v.eq_ignore_ascii_case("none"));
    if req.no_gpu {
        if let Some(video) = explicit_video {
            warnings.push(
                t!(
                    "error.bench_no_gpu_with_video",
                    locale = loc,
                    video = video
                )
                .into_owned(),
            );
        }
        if req.bench.mode.is_dmabuf() {
            warnings.push(
                t!(
                    "error.bench_no_gpu_with_dmabuf",
                    locale = loc,
                    mode = req.bench.mode.cli_name()
                )
                .into_owned(),
            );
        }
    }
    warnings
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestartConfirmAction {
    StartServer,
    ReissueCerts,
}

#[derive(Debug, Clone)]
pub struct ConfirmRestartServerState {
    pub action: RestartConfirmAction,
    pub device_id: String,
    pub device_name: String,
    pub auth: SshAuth,
    pub active_count: usize,
    pub active_labels: Vec<String>,
}

#[derive(Debug, Clone)]
pub enum ModalState {
    None,
    AddDevice(AddDeviceForm),
    SshAction(SshActionForm),
    ConfirmRestartServer(ConfirmRestartServerState),
    DeviceSettings(DeviceSettingsForm),
    LaunchBench(BenchLaunchForm),
    About,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::UiLanguage;
    use std::collections::HashMap;
    use std::path::PathBuf;

    fn sample_device() -> RemoteDevice {
        RemoteDevice {
            id: "dev1".to_string(),
            name: "Dev One".to_string(),
            host: "192.168.1.10".to_string(),
            quic_port: 4433,
            ssh_user: "oku".to_string(),
            ssh_port: 22,
            server_name: "quic-waypipe-dev1".to_string(),
            remote_bin: "quic-waypipe-server".to_string(),
            cert_dir: PathBuf::from("/tmp/certs"),
            quic_options: DeviceQuicOptions::default(),
            installed_apps: HashMap::new(),
            cached_remote_apps: Vec::new(),
        }
    }

    #[test]
    fn test_log_store_push_eviction_and_clear() {
        let mut store = LogStore::new(3);
        assert_eq!(store.len(), 0);
        assert_eq!(store.error_count(), 0);

        store.push_info("10:00:00", "準備完了");
        store.push_error("10:00:01", "接続失敗", "line1\n  line2");
        store.push_info("10:00:02", "再試行");
        assert_eq!(store.len(), 3);
        assert_eq!(store.error_count(), 1);
        assert_eq!(
            store.render_text(),
            "[10:00:00] [INFO]  準備完了\n[10:00:01] [ERROR] 接続失敗\nline1\n  line2\n[10:00:02] [INFO]  再試行"
        );

        store.push_info("10:00:03", "復旧");
        assert_eq!(store.len(), 3);
        assert!(!store.render_text().contains("10:00:00"));
        assert!(store.render_text().contains("[10:00:03] [INFO]  復旧"));

        store.clear();
        assert_eq!(store.len(), 0);
        assert_eq!(store.error_count(), 0);
        assert_eq!(store.render_text(), "");
    }

    #[test]
    fn test_matches_app_filter() {
        let app = RemoteDesktopApp {
            id: "org.kde.kate.desktop".to_string(),
            name: "Kate".to_string(),
            generic_name: None,
            comment: None,
            exec: "kate -b".to_string(),
            command_args: vec!["kate".to_string(), "-b".to_string()],
            icon: None,
            categories: vec![],
            terminal: false,
            startup_wm_class: None,
        };

        assert!(matches_app_filter(&app, false, "", AppInstallFilter::All));
        assert!(matches_app_filter(&app, true, "", AppInstallFilter::All));
        assert!(!matches_app_filter(
            &app,
            false,
            "",
            AppInstallFilter::InstalledOnly
        ));
        assert!(matches_app_filter(
            &app,
            true,
            "",
            AppInstallFilter::InstalledOnly
        ));
        assert!(matches_app_filter(
            &app,
            true,
            "kate",
            AppInstallFilter::InstalledOnly
        ));
        assert!(!matches_app_filter(
            &app,
            true,
            "firefox",
            AppInstallFilter::InstalledOnly
        ));
    }

    #[test]
    fn test_profile_default_placeholders() {
        assert_eq!(
            profile_default_placeholders(ProfilePreset::Lan),
            (
                "lz4".to_string(),
                "h264,hw,bpf=400000".to_string(),
                "0".to_string(),
                "512".to_string(),
                "128".to_string(),
            )
        );
        assert_eq!(
            profile_default_placeholders(ProfilePreset::Wan),
            (
                "lz4".to_string(),
                "h264,hw,bpf=250000".to_string(),
                "3".to_string(),
                "256".to_string(),
                "96".to_string(),
            )
        );
        assert_eq!(
            profile_default_placeholders(ProfilePreset::Slow),
            (
                "zstd=3".to_string(),
                "h264,sw,bpf=100000".to_string(),
                "3".to_string(),
                "48".to_string(),
                "36".to_string(),
            )
        );
    }

    #[test]
    fn test_form_validation_and_pane_clamping() {
        let loc = UiLanguage::En.as_str();

        let mut add_form = AddDeviceForm {
            host: "10.0.0.2".to_string(),
            ssh_user: "alice".to_string(),
            ..Default::default()
        };
        assert!(add_form.validate(loc).is_ok());
        add_form.quic_port = "not-a-port".to_string();
        assert_eq!(
            add_form.validate(loc).unwrap_err(),
            t!("error.invalid_quic_port", locale = loc)
        );
        add_form.quic_port = "4433".to_string();
        add_form.ssh_port = "99999".to_string();
        assert_eq!(
            add_form.validate(loc).unwrap_err(),
            t!("error.invalid_ssh_port", locale = loc)
        );

        let mut dev = sample_device();
        let mut dev_form = DeviceSettingsForm::from_device(&dev);
        assert_eq!(dev_form.profile, ProfilePreset::Wan);
        dev_form.threads = "abc".to_string();
        assert!(dev_form.validate(loc).is_err());
        dev_form.threads = "4".to_string();
        dev_form.bulk_threshold_kb = "bad".to_string();
        assert!(dev_form.validate(loc).is_err());
        dev_form.bulk_threshold_kb = "128".to_string();
        dev_form.audio_bitrate_kbps = "bad".to_string();
        assert!(dev_form.validate(loc).is_err());
        dev_form.audio_bitrate_kbps = "64".to_string();
        dev_form.audio = AudioMode::Opus;
        dev_form.audio_mic = true;
        let (opts, bin) = dev_form.validate(loc).unwrap();
        assert_eq!(opts.threads, Some(4));
        assert_eq!(opts.bulk_threshold_kb, Some(128));
        assert_eq!(opts.audio, AudioMode::Opus);
        assert!(opts.audio_mic);
        assert_eq!(opts.audio_bitrate_kbps, Some(64));
        assert_eq!(bin, "quic-waypipe-server");

        dev.quic_options = opts;
        assert_eq!(
            effective_app_default_placeholders(&dev),
            (
                "lz4".to_string(),
                "h264,hw,bpf=250000".to_string(),
                "4".to_string(),
                "64".to_string(),
            )
        );
        dev.quic_options.compress = Some("zstd=1".to_string());
        dev.quic_options.video = Some("none".to_string());
        assert_eq!(
            effective_app_default_placeholders(&dev),
            (
                "zstd=1".to_string(),
                "none".to_string(),
                "4".to_string(),
                "64".to_string(),
            )
        );

        let mut app_form = AppLaunchFormState::from_device_and_app(&dev, "app.desktop");
        // Inherits device defaults (dev.quic_options.no_gpu == false, xwayland == true, audio == Opus, audio_mic == true)
        assert!(!app_form.no_gpu);
        assert!(app_form.xwayland);
        assert_eq!(app_form.audio, AudioMode::Opus);
        assert!(app_form.audio_mic);
        app_form.threads = "bad".to_string();
        assert!(app_form.to_options(loc).is_err());
        app_form.threads = "2".to_string();
        app_form.audio_bitrate_kbps = "bad".to_string();
        assert!(app_form.to_options(loc).is_err());
        app_form.audio_bitrate_kbps = "96".to_string();
        app_form.compress = "  zstd=3  ".to_string();
        let app_opts_inherited = app_form.to_options(loc).unwrap();
        assert!(!app_opts_inherited.no_gpu);
        assert!(app_opts_inherited.xwayland);
        assert_eq!(app_opts_inherited.audio, AudioMode::Opus);
        assert!(app_opts_inherited.audio_mic);

        app_form.no_gpu = true;
        app_form.xwayland = false;
        app_form.audio = AudioMode::Pulse;
        app_form.audio_mic = false;
        let app_opts = app_form.to_options(loc).unwrap();
        assert_eq!(app_opts.compress.as_deref(), Some("zstd=3"));
        assert_eq!(app_opts.video, None);
        assert!(app_opts.no_gpu);
        assert_eq!(app_opts.threads, Some(2));
        assert!(!app_opts.xwayland);
        assert_eq!(app_opts.audio, AudioMode::Pulse);
        assert!(!app_opts.audio_mic);
        assert_eq!(app_opts.audio_bitrate_kbps, Some(96));

        let (l, c) = clamp_pane_widths(200.0, 200.0, 1180.0);
        assert_eq!(l, MIN_LEFT_WIDTH);
        assert_eq!(c, MIN_CENTER_WIDTH);
        let (l2, c2) = clamp_pane_widths(900.0, 900.0, 1180.0);
        assert!(l2 + c2 + MIN_RIGHT_WIDTH <= 1180.0);
    }

    #[test]
    fn test_next_focus_index() {
        assert_eq!(next_focus_index(0, None, false), None);
        assert_eq!(next_focus_index(0, Some(0), true), None);

        assert_eq!(next_focus_index(4, None, false), Some(0));
        assert_eq!(next_focus_index(4, Some(0), false), Some(1));
        assert_eq!(next_focus_index(4, Some(3), false), Some(0));

        assert_eq!(next_focus_index(4, None, true), Some(3));
        assert_eq!(next_focus_index(4, Some(0), true), Some(3));
        assert_eq!(next_focus_index(4, Some(2), true), Some(1));
    }

    #[test]
    fn test_clamped_step_index_and_option_stepping() {
        assert_eq!(clamped_step_index(0, None, false), None);
        assert_eq!(clamped_step_index(0, Some(0), true), None);

        assert_eq!(clamped_step_index(3, None, false), Some(0));
        assert_eq!(clamped_step_index(3, Some(0), false), Some(1));
        assert_eq!(clamped_step_index(3, Some(2), false), Some(2));

        assert_eq!(clamped_step_index(3, None, true), Some(2));
        assert_eq!(clamped_step_index(3, Some(0), true), Some(0));
        assert_eq!(clamped_step_index(3, Some(2), true), Some(1));

        assert_eq!(step_audio_mode(AudioMode::None, true), AudioMode::None);
        assert_eq!(step_audio_mode(AudioMode::None, false), AudioMode::Pulse);
        assert_eq!(step_audio_mode(AudioMode::Pulse, false), AudioMode::Opus);
        assert_eq!(step_audio_mode(AudioMode::Opus, false), AudioMode::Opus);
        assert_eq!(step_audio_mode(AudioMode::Opus, true), AudioMode::Pulse);

        assert_eq!(cycle_audio_mode(AudioMode::None), AudioMode::Pulse);
        assert_eq!(cycle_audio_mode(AudioMode::Pulse), AudioMode::Opus);
        assert_eq!(cycle_audio_mode(AudioMode::Opus), AudioMode::None);

        assert_eq!(
            step_profile_preset(ProfilePreset::Lan, true),
            ProfilePreset::Lan
        );
        assert_eq!(
            step_profile_preset(ProfilePreset::Lan, false),
            ProfilePreset::Wan
        );
        assert_eq!(
            step_profile_preset(ProfilePreset::Slow, false),
            ProfilePreset::Slow
        );
        assert_eq!(
            step_profile_preset(ProfilePreset::Slow, true),
            ProfilePreset::Wan
        );

        assert_eq!(
            cycle_profile_preset(ProfilePreset::Lan),
            ProfilePreset::Wan
        );
        assert_eq!(
            cycle_profile_preset(ProfilePreset::Slow),
            ProfilePreset::Lan
        );
    }

    #[test]
    fn test_log_store_push_warn_and_bench_helpers() {
        let mut store = LogStore::new(5);
        store.push_warn("12:00:00", "Bench 設定警告", "detail line\n  indented line");
        let rendered = store.render_text();
        assert_eq!(
            rendered,
            "[12:00:00] [WARN]  Bench 設定警告\ndetail line\n  indented line"
        );
        assert_eq!(store.error_count(), 0);

        assert_eq!(
            parse_important_client_log_line("[QWP_LOG:ERROR][bench] DMABUF init failed"),
            Some((
                ClientLogLevel::Error,
                "bench".to_string(),
                "DMABUF init failed".to_string()
            ))
        );
        assert_eq!(
            parse_important_client_log_line("[QWP_LOG:WARN][server] auto-enabled --no-gpu"),
            Some((
                ClientLogLevel::Warn,
                "server".to_string(),
                "auto-enabled --no-gpu".to_string()
            ))
        );
        assert_eq!(
            parse_important_client_log_line("2026-12-06T12:00:00Z INFO connected to server"),
            None
        );
        assert_eq!(parse_important_client_log_line("[QWP_LOG:WARN][bench]   "), None);

        let loc = UiLanguage::En.as_str();
        let mut dev = sample_device();
        let mut form = BenchLaunchForm::from_device(&dev, None);
        assert_eq!(form.mode, BenchBufferMode::DmabufXr24);
        assert_eq!(form.fps, "60");
        assert!(form.show_graph);
        assert!(form.show_hud_controls);
        assert!(!form.strict_mode);

        form.fps = "0".to_string();
        assert!(form.validate(loc).is_err());
        form.fps = "241".to_string();
        assert!(form.validate(loc).is_err());
        form.fps = "120".to_string();
        form.duration_secs = "0".to_string();
        assert!(form.validate(loc).is_err());
        form.duration_secs = "15".to_string();
        form.threads = "abc".to_string();
        assert!(form.validate(loc).is_err());
        form.threads = "4".to_string();
        form.mode = BenchBufferMode::DmabufAr24;
        form.pattern = BenchLoadPattern::Entropy;
        form.resolution = BenchResolution::Fhd1920x1080;
        form.pacing = BenchPacingMode::FrameCallback;
        form.strict_mode = true;
        form.show_graph = false;
        form.show_hud_controls = false;
        form.compress = "zstd=1".to_string();
        form.video = "h264,hw".to_string();
        form.no_gpu = false;

        let req = form.validate(loc).unwrap();
        assert_eq!(
            build_bench_cli_args("dev1", Some(Path::new("/tmp/qwp")), &req),
            vec![
                "--device",
                "dev1",
                "--config-dir",
                "/tmp/qwp",
                "--compress",
                "zstd=1",
                "--video",
                "h264,hw",
                "--gpu",
                "--threads",
                "4",
                "--audio",
                "none",
                "--",
                "quic-waypipe-bench",
                "--mode",
                "dmabuf-ar24",
                "--strict-mode",
                "--pattern",
                "entropy",
                "--resolution",
                "1920x1080",
                "--fps",
                "120",
                "--pacing",
                "frame-callback",
                "--duration",
                "15",
                "--no-graph",
                "--no-hud-controls",
            ]
        );

        let default_req = BenchLaunchForm::from_device(&dev, None).validate(loc).unwrap();
        assert_eq!(
            build_bench_cli_args("dev1", None, &default_req),
            vec![
                "--device",
                "dev1",
                "--gpu",
                "--audio",
                "none",
                "--",
                "quic-waypipe-bench",
                "--mode",
                "dmabuf-xr24",
                "--pattern",
                "plasma",
                "--resolution",
                "1280x720",
                "--fps",
                "60",
                "--pacing",
                "fixed",
            ]
        );

        assert!(check_bench_device_config_warnings(&dev, &default_req, loc).is_empty());
        dev.quic_options.no_gpu = true;
        dev.quic_options.video = Some("h264,hw".to_string());
        let no_gpu_req = BenchLaunchForm::from_device(&dev, None).validate(loc).unwrap();
        let warns = check_bench_device_config_warnings(&dev, &no_gpu_req, loc);
        assert_eq!(warns.len(), 2);
        assert!(warns[0].contains("h264,hw"));
        assert!(warns[1].contains("dmabuf-xr24"));

        assert_eq!(
            step_bench_buffer_mode(BenchBufferMode::DmabufXr24, false),
            BenchBufferMode::DmabufAr24
        );
        assert_eq!(
            cycle_bench_buffer_mode(BenchBufferMode::Shm),
            BenchBufferMode::DmabufXr24
        );
        assert_eq!(
            step_bench_load_pattern(BenchLoadPattern::Plasma, false),
            BenchLoadPattern::Entropy
        );
        assert_eq!(
            cycle_bench_load_pattern(BenchLoadPattern::Partial),
            BenchLoadPattern::Plasma
        );
        assert_eq!(
            step_bench_resolution(BenchResolution::Hd1280x720, false),
            BenchResolution::Fhd1920x1080
        );
        assert_eq!(
            cycle_bench_resolution(BenchResolution::Fhd1920x1080),
            BenchResolution::Svga800x600
        );
        assert_eq!(
            step_bench_pacing_mode(BenchPacingMode::Fixed, false),
            BenchPacingMode::FrameCallback
        );
        assert_eq!(
            cycle_bench_pacing_mode(BenchPacingMode::FrameCallback),
            BenchPacingMode::Fixed
        );
    }
}
