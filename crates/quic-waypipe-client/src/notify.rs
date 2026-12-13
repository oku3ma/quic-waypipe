use std::fs;
use std::io::{BufRead, ErrorKind, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde::Deserialize;
use tracing::{debug, warn};

use quic_waypipe_core::control::{VideoErrorKind, VideoErrorSide};
use quic_waypipe_core::profile::{CongestionAlgorithm, ProfilePreset};

const NOTIFY_TIMEOUT: Duration = Duration::from_secs(3);
const CONFIRM_DIALOG_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_ERROR_DIALOG_CHARS: usize = 2000;

#[derive(Debug, Deserialize)]
struct PartialGuiSettings {
    #[serde(default)]
    language: Option<String>,
}

fn is_japanese_locale(locale: &str) -> bool {
    let lower = locale.trim().to_ascii_lowercase();
    lower == "ja" || lower.starts_with("ja_") || lower.starts_with("ja-")
}

fn prefer_japanese_from_env() -> bool {
    for key in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Ok(val) = std::env::var(key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() && trimmed != "C" && trimmed != "POSIX" {
                return is_japanese_locale(trimmed);
            }
        }
    }
    false
}

/// Resolve whether desktop notifications should use Japanese based on `gui-settings.json`
/// and standard POSIX locale environment variables.
pub fn should_use_japanese(config_dir: &Path) -> bool {
    let prefs_path = config_dir.join("gui-settings.json");
    if let Ok(raw) = fs::read_to_string(&prefs_path) {
        if let Ok(parsed) = serde_json::from_str::<PartialGuiSettings>(&raw) {
            if let Some(lang) = parsed.language.as_deref() {
                match lang.trim().to_ascii_lowercase().as_str() {
                    "ja" => return true,
                    "en" => return false,
                    _ => {}
                }
            }
        }
    }
    prefer_japanese_from_env()
}

/// Format `(title, body)` for the inactive `--video` desktop notification.
pub fn format_video_inactive_notification(
    japanese: bool,
    app_name: &str,
    buffer_bytes: u64,
) -> (String, String) {
    let mb = buffer_bytes as f64 / (1024.0 * 1024.0);
    if japanese {
        (
            "quic-waypipe: 映像エンコードが無効です".to_string(),
            format!(
                "{app_name} は映像エンコード非対応の形式（AR24 等）で動作しています（圧縮バッファ転送: {mb:.1} MiB）。quic-waypipe-gui のアプリ設定で「GPU / DMABUF転送: 無効 (--no-gpu)」や圧縮方式の変更を検討してください。"
            ),
        )
    } else {
        (
            "quic-waypipe: Video encoding inactive".to_string(),
            format!(
                "{app_name} fell back to compressed buffer transfers ({mb:.1} MiB, e.g. AR24 alpha DMABUF). Consider enabling --no-gpu or adjusting compression in quic-waypipe-gui."
            ),
        )
    }
}

/// Format `(title, body)` for a `waypipe --video` error desktop notification.
pub fn format_video_error_notification(
    japanese: bool,
    app_name: &str,
    side: VideoErrorSide,
    kind: VideoErrorKind,
    detail: &str,
) -> (String, String) {
    let side_label = if japanese {
        match side {
            VideoErrorSide::Server => "サーバー側",
            VideoErrorSide::Client => "クライアント側",
        }
    } else {
        match side {
            VideoErrorSide::Server => "server",
            VideoErrorSide::Client => "client",
        }
    };

    if japanese {
        match kind {
            VideoErrorKind::HwUnsupported => (
                "quic-waypipe: ハードウェア映像処理非対応".to_string(),
                format!(
                    "{app_name}（{side_label}）は指定されたハードウェア映像エンコード/デコードに非対応です。映像コーデック設定（--video）を h264,sw / h264,hwenc,swdec / none 等へ変更してください。（詳細: {detail}）"
                ),
            ),
            VideoErrorKind::ImageSizeTooSmall => (
                "quic-waypipe: 映像エンコードサイズエラー".to_string(),
                format!(
                    "{app_name}（{side_label}）で映像エンコード最小サイズ未満（AV1 の 128x128 以下等）の描画が発生しました。映像コーデック設定（--video）を h264 や none 等へ変更してください。（詳細: {detail}）"
                ),
            ),
            VideoErrorKind::FormatNotSupported => (
                "quic-waypipe: 映像フォーマット非対応エラー".to_string(),
                format!(
                    "{app_name}（{side_label}）で映像フォーマット／デコード非対応エラーが発生しました。映像コーデック設定（--video）を h264,sw / h264,hwenc,swdec / none 等へ変更してください。（詳細: {detail}）"
                ),
            ),
            VideoErrorKind::CodecInitFailed | VideoErrorKind::RuntimeFailed => (
                "quic-waypipe: 映像エンコード／デコードエラー".to_string(),
                format!(
                    "{app_name}（{side_label}）で waypipe の映像処理エラーが発生しました。映像コーデック設定（--video）の見直し（例: h264,sw や none）を検討してください。（詳細: {detail}）"
                ),
            ),
        }
    } else {
        match kind {
            VideoErrorKind::HwUnsupported => (
                "quic-waypipe: Hardware video unsupported".to_string(),
                format!(
                    "{app_name} ({side_label}) does not support the requested hardware video codec. Change --video to h264,sw, h264,hwenc,swdec, or none in settings. (Detail: {detail})"
                ),
            ),
            VideoErrorKind::ImageSizeTooSmall => (
                "quic-waypipe: Video image size too small".to_string(),
                format!(
                    "{app_name} ({side_label}) rendered a surface smaller than the codec minimum (e.g. AV1 <= 128x128). Change --video to h264 or none in settings. (Detail: {detail})"
                ),
            ),
            VideoErrorKind::FormatNotSupported => (
                "quic-waypipe: Video format not supported".to_string(),
                format!(
                    "{app_name} ({side_label}) reported an unsupported video format or decoder. Change --video to h264,sw, h264,hwenc,swdec, or none in settings. (Detail: {detail})"
                ),
            ),
            VideoErrorKind::CodecInitFailed | VideoErrorKind::RuntimeFailed => (
                "quic-waypipe: Video encode/decode error".to_string(),
                format!(
                    "{app_name} ({side_label}) encountered a waypipe video error. Consider changing --video (e.g. h264,sw or none) in settings. (Detail: {detail})"
                ),
            ),
        }
    }
}

fn wait_with_timeout(mut child: Child, timeout: Duration) -> std::io::Result<bool> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status.success());
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(false);
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn run_notify_send(bin: &Path, icon: &str, title: &str, body: &str) -> std::io::Result<bool> {
    let child = Command::new(bin)
        .args([
            "-a",
            "quic-waypipe",
            "-u",
            "normal",
            "-i",
            icon,
            "--",
            title,
            body,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    wait_with_timeout(child, NOTIFY_TIMEOUT)
}

fn run_gdbus_notify(icon: &str, title: &str, body: &str) -> std::io::Result<bool> {
    let child = Command::new("gdbus")
        .args([
            "call",
            "--session",
            "--dest",
            "org.freedesktop.Notifications",
            "--object-path",
            "/org/freedesktop/Notifications",
            "--method",
            "org.freedesktop.Notifications.Notify",
            "quic-waypipe",
            "0",
            icon,
            title,
            body,
            "[]",
            "{}",
            "5000",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    wait_with_timeout(child, NOTIFY_TIMEOUT)
}

fn deliver_desktop_notification(
    icon: &str,
    title: &str,
    body: &str,
    notify_bin_override: Option<&Path>,
    disable_desktop_notify: bool,
) {
    if disable_desktop_notify
        || std::env::var("QWP_DISABLE_DESKTOP_NOTIFY").ok().as_deref() == Some("1")
    {
        return;
    }

    let env_bin = std::env::var_os("QWP_NOTIFY_SEND_BIN")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let has_explicit_override = notify_bin_override.is_some() || env_bin.is_some();
    let notify_bin = notify_bin_override
        .map(Path::to_path_buf)
        .or(env_bin)
        .unwrap_or_else(|| PathBuf::from("notify-send"));

    match run_notify_send(&notify_bin, icon, title, body) {
        Ok(true) => return,
        Ok(false) => {
            debug!(bin = %notify_bin.display(), "notify-send exited non-zero or timed out");
            if has_explicit_override {
                return;
            }
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {
            debug!(bin = %notify_bin.display(), "notify-send not found");
            if has_explicit_override {
                return;
            }
        }
        Err(err) => {
            debug!(bin = %notify_bin.display(), error = %err, "failed executing notify-send");
            if has_explicit_override {
                return;
            }
        }
    }

    match run_gdbus_notify(icon, title, body) {
        Ok(true) => {}
        Ok(false) => debug!("gdbus notification call exited non-zero or timed out"),
        Err(err) => debug!(error = %err, "failed executing gdbus notification fallback"),
    }
}

/// Send a local desktop notification informing the user about a continuable runtime warning.
pub fn send_warn_notification(
    title: &str,
    body: &str,
    notify_bin_override: Option<&Path>,
    disable_desktop_notify: bool,
) {
    deliver_desktop_notification(
        "dialog-warning",
        title,
        body,
        notify_bin_override,
        disable_desktop_notify,
    );
}

/// Send a local desktop notification informing the user that `--video` is inactive.
/// Never returns an error to callers; failures are logged at `debug` level.
pub fn send_video_inactive_notification(
    config_dir: &Path,
    app_name: &str,
    buffer_bytes: u64,
    notify_bin_override: Option<&Path>,
    disable_desktop_notify: bool,
) {
    let japanese = should_use_japanese(config_dir);
    let (title, body) = format_video_inactive_notification(japanese, app_name, buffer_bytes);
    deliver_desktop_notification(
        "dialog-warning",
        &title,
        &body,
        notify_bin_override,
        disable_desktop_notify,
    );
}

/// Send a local desktop notification informing the user about a `waypipe --video` error.
/// Never returns an error to callers; failures are logged at `debug` level.
pub fn send_video_error_notification(
    config_dir: &Path,
    app_name: &str,
    side: VideoErrorSide,
    kind: VideoErrorKind,
    detail: &str,
    notify_bin_override: Option<&Path>,
    disable_desktop_notify: bool,
) {
    let japanese = should_use_japanese(config_dir);
    let (title, body) = format_video_error_notification(japanese, app_name, side, kind, detail);
    deliver_desktop_notification(
        "dialog-warning",
        &title,
        &body,
        notify_bin_override,
        disable_desktop_notify,
    );
}

fn format_profile_label(profile: ProfilePreset, congestion: CongestionAlgorithm) -> String {
    let p = match profile {
        ProfilePreset::Lan => "lan",
        ProfilePreset::Wan => "wan",
        ProfilePreset::Slow => "slow",
    };
    let c = match congestion {
        CongestionAlgorithm::Cubic => "cubic",
        CongestionAlgorithm::Bbr => "bbr",
    };
    format!("{p}/{c}")
}

/// Format `(title, body)` for the confirmation dialog when reconfiguring an active server transport profile.
#[allow(clippy::too_many_arguments)]
pub fn format_transport_reconfigure_confirmation(
    japanese: bool,
    app_name: &str,
    current_profile: ProfilePreset,
    current_congestion: CongestionAlgorithm,
    desired_profile: ProfilePreset,
    desired_congestion: CongestionAlgorithm,
    active_count: usize,
    active_labels: &[String],
) -> (String, String) {
    let cur = format_profile_label(current_profile, current_congestion);
    let next = format_profile_label(desired_profile, desired_congestion);
    let apps = if active_labels.is_empty() {
        if japanese {
            "不明".to_string()
        } else {
            "unknown".to_string()
        }
    } else {
        active_labels.join(", ")
    };

    if japanese {
        (
            "quic-waypipe: 稼働中セッションの停止確認".to_string(),
            format!(
                "現在サーバー上で {active_count} 件のセッション（{apps}）が確立中です（現在: {cur}）。\n\
                 {app_name} を新しい設定（{next}）で起動すると、稼働中のセッションは停止されます。\n\n\
                 セッションを停止して {app_name} を起動しますか？"
            ),
        )
    } else {
        (
            "quic-waypipe: Stop Active Sessions?".to_string(),
            format!(
                "There are currently {active_count} active session(s) on the server ({apps}, profile: {cur}).\n\
                 Launching {app_name} with the updated transport settings ({next}) will stop those running sessions.\n\n\
                 Stop active sessions and launch {app_name}?"
            ),
        )
    }
}

/// Outcome of prompting the user before disconnecting active server sessions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfirmReconfigureOutcome {
    Confirmed,
    Declined,
    Unavailable,
}

enum ConfirmDialogOutcome {
    Answered(bool),
    NotFound,
}

fn run_confirm_dialog_command(bin: &Path, args: &[&str]) -> ConfirmDialogOutcome {
    match Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => match wait_with_timeout(child, CONFIRM_DIALOG_TIMEOUT) {
            Ok(confirmed) => ConfirmDialogOutcome::Answered(confirmed),
            Err(err) => {
                debug!(bin = %bin.display(), error = %err, "failed waiting on confirmation dialog");
                ConfirmDialogOutcome::Answered(false)
            }
        },
        Err(err) if err.kind() == ErrorKind::NotFound => ConfirmDialogOutcome::NotFound,
        Err(err) => {
            debug!(bin = %bin.display(), error = %err, "failed spawning confirmation dialog");
            ConfirmDialogOutcome::Answered(false)
        }
    }
}

/// Prompt the user before disconnecting active server sessions to apply a new transport profile.
#[allow(clippy::too_many_arguments)]
pub fn confirm_transport_reconfigure(
    config_dir: &Path,
    app_name: &str,
    current_profile: ProfilePreset,
    current_congestion: CongestionAlgorithm,
    desired_profile: ProfilePreset,
    desired_congestion: CongestionAlgorithm,
    active_count: usize,
    active_labels: &[String],
    confirm_bin_override: Option<&Path>,
) -> ConfirmReconfigureOutcome {
    let japanese = should_use_japanese(config_dir);
    let (title, body) = format_transport_reconfigure_confirmation(
        japanese,
        app_name,
        current_profile,
        current_congestion,
        desired_profile,
        desired_congestion,
        active_count,
        active_labels,
    );

    let env_bin = std::env::var_os("QWP_CONFIRM_DIALOG_BIN")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    if let Some(custom_bin) = confirm_bin_override.or(env_bin.as_deref()) {
        return match run_confirm_dialog_command(
            custom_bin,
            &["--title", &title, "--text", &body],
        ) {
            ConfirmDialogOutcome::Answered(true) => ConfirmReconfigureOutcome::Confirmed,
            ConfirmDialogOutcome::Answered(false) => ConfirmReconfigureOutcome::Declined,
            ConfirmDialogOutcome::NotFound => {
                warn!(bin = %custom_bin.display(), "confirmation dialog override binary not found");
                ConfirmReconfigureOutcome::Unavailable
            }
        };
    }

    let (ok_label, cancel_label) = if japanese {
        ("停止して起動", "キャンセル")
    } else {
        ("Stop & Launch", "Cancel")
    };

    let prefer_kde = std::env::var("XDG_CURRENT_DESKTOP")
        .map(|d| d.to_ascii_lowercase().contains("kde"))
        .unwrap_or(false);

    let try_zenity = || {
        run_confirm_dialog_command(
            Path::new("zenity"),
            &[
                "--question",
                "--no-markup",
                "--icon=dialog-warning",
                "--title",
                &title,
                "--text",
                &body,
                "--ok-label",
                ok_label,
                "--cancel-label",
                cancel_label,
            ],
        )
    };
    let try_kdialog = || {
        run_confirm_dialog_command(
            Path::new("kdialog"),
            &[
                "--warningyesno",
                &body,
                "--title",
                &title,
                "--yes-label",
                ok_label,
                "--no-label",
                cancel_label,
            ],
        )
    };

    let primary = if prefer_kde { try_kdialog() } else { try_zenity() };
    match primary {
        ConfirmDialogOutcome::Answered(true) => return ConfirmReconfigureOutcome::Confirmed,
        ConfirmDialogOutcome::Answered(false) => return ConfirmReconfigureOutcome::Declined,
        ConfirmDialogOutcome::NotFound => {}
    }

    let secondary = if prefer_kde { try_zenity() } else { try_kdialog() };
    match secondary {
        ConfirmDialogOutcome::Answered(true) => return ConfirmReconfigureOutcome::Confirmed,
        ConfirmDialogOutcome::Answered(false) => return ConfirmReconfigureOutcome::Declined,
        ConfirmDialogOutcome::NotFound => {}
    }

    if std::io::stdin().is_terminal() {
        let mut stderr = std::io::stderr();
        let _ = writeln!(stderr, "\n{title}\n{body}");
        let _ = write!(stderr, "[y/N]: ");
        let _ = stderr.flush();
        let mut line = String::new();
        if std::io::stdin().lock().read_line(&mut line).is_ok() {
            let trimmed = line.trim().to_ascii_lowercase();
            return if matches!(trimmed.as_str(), "y" | "yes") {
                ConfirmReconfigureOutcome::Confirmed
            } else {
                ConfirmReconfigureOutcome::Declined
            };
        }
        return ConfirmReconfigureOutcome::Declined;
    }

    warn!("no confirmation dialog tool (zenity/kdialog) or interactive TTY available; cannot confirm transport reconfiguration");
    ConfirmReconfigureOutcome::Unavailable
}

fn has_graphical_display() -> bool {
    if std::env::var("QWP_GUI_NO_DIALOG").ok().as_deref() == Some("1") {
        return false;
    }
    #[cfg(unix)]
    {
        let has_wayland = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
        let has_x11 = std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty());
        if !has_wayland && !has_x11 {
            return false;
        }
    }
    true
}

fn resolve_gui_bin(override_bin: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = override_bin {
        return Some(p.to_path_buf());
    }
    if let Some(env_bin) = std::env::var_os("QWP_GUI_BIN").filter(|s| !s.is_empty()) {
        return Some(PathBuf::from(env_bin));
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            let sibling = parent.join("quic-waypipe-gui");
            if sibling.is_file() {
                return Some(sibling);
            }
        }
    }
    Some(PathBuf::from("quic-waypipe-gui"))
}

fn truncate_chars(raw: &str, max_chars: usize) -> String {
    let mut chars = raw.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}...")
    } else {
        prefix
    }
}

/// Show a fatal error dialog for unrecoverable launch/runtime failures (used when launched
/// non-interactively such as from `.desktop` launchers).
///
/// Order: `quic-waypipe-gui --show-error-dialog` -> `zenity --error` -> `kdialog --error` ->
/// OS desktop notification fallback.
pub fn show_fatal_error_dialog(
    config_dir: &Path,
    title: &str,
    body: &str,
    gui_bin_override: Option<&Path>,
) {
    if !has_graphical_display() {
        return;
    }
    show_fatal_error_dialog_inner(config_dir, title, body, gui_bin_override);
}

fn show_fatal_error_dialog_inner(
    config_dir: &Path,
    title: &str,
    body: &str,
    gui_bin_override: Option<&Path>,
) {
    let clean_body = truncate_chars(body.trim(), MAX_ERROR_DIALOG_CHARS);

    if let Some(gui_bin) = resolve_gui_bin(gui_bin_override) {
        let mut cmd = Command::new(&gui_bin);
        cmd.arg("--config-dir")
            .arg(config_dir)
            .arg("--show-error-dialog")
            .arg("--error-title")
            .arg(title)
            .arg("--error-message")
            .arg(&clean_body)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        match cmd.spawn() {
            Ok(_child) => return,
            Err(err) => {
                debug!(bin = %gui_bin.display(), error = %err, "failed spawning quic-waypipe-gui error dialog");
            }
        }
    }

    let prefer_kde = std::env::var("XDG_CURRENT_DESKTOP")
        .map(|d| d.to_ascii_lowercase().contains("kde"))
        .unwrap_or(false);
    let try_zenity = || {
        Command::new("zenity")
            .args([
                "--error",
                "--no-markup",
                "--title",
                title,
                "--text",
                &clean_body,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
    };
    let try_kdialog = || {
        Command::new("kdialog")
            .args(["--error", &clean_body, "--title", title])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
    };

    let primary = if prefer_kde { try_kdialog() } else { try_zenity() };
    if primary.is_ok() {
        return;
    }
    let secondary = if prefer_kde { try_zenity() } else { try_kdialog() };
    if secondary.is_ok() {
        return;
    }

    deliver_desktop_notification("dialog-error", title, &clean_body, None, false);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn test_format_transport_reconfigure_confirmation_ja_and_en() {
        let (title_ja, body_ja) = format_transport_reconfigure_confirmation(
            true,
            "Firefox",
            ProfilePreset::Wan,
            CongestionAlgorithm::Bbr,
            ProfilePreset::Slow,
            CongestionAlgorithm::Cubic,
            2,
            &["gimp".to_string(), "xterm".to_string()],
        );
        assert!(title_ja.contains("停止確認"));
        assert!(body_ja.contains("2 件"));
        assert!(body_ja.contains("gimp, xterm"));
        assert!(body_ja.contains("wan/bbr"));
        assert!(body_ja.contains("slow/cubic"));
        assert!(body_ja.contains("Firefox"));

        let (title_en, body_en) = format_transport_reconfigure_confirmation(
            false,
            "Firefox",
            ProfilePreset::Wan,
            CongestionAlgorithm::Bbr,
            ProfilePreset::Slow,
            CongestionAlgorithm::Bbr,
            1,
            &["xterm".to_string()],
        );
        assert!(title_en.contains("Stop Active Sessions"));
        assert!(body_en.contains("1 active session"));
        assert!(body_en.contains("xterm"));
        assert!(body_en.contains("wan/bbr"));
        assert!(body_en.contains("slow/bbr"));
    }

    #[test]
    fn test_confirm_transport_reconfigure_mock_yes_and_no() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("qwp-confirm-test-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let yes_bin = dir.join("yes.sh");
        let no_bin = dir.join("no.sh");
        fs::write(&yes_bin, "#!/bin/sh\nexit 0\n").unwrap();
        fs::write(&no_bin, "#!/bin/sh\nexit 1\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&yes_bin, fs::Permissions::from_mode(0o755)).unwrap();
            fs::set_permissions(&no_bin, fs::Permissions::from_mode(0o755)).unwrap();
        }

        assert_eq!(
            confirm_transport_reconfigure(
                &dir,
                "AppA",
                ProfilePreset::Wan,
                CongestionAlgorithm::Bbr,
                ProfilePreset::Slow,
                CongestionAlgorithm::Bbr,
                1,
                &["appB".to_string()],
                Some(&yes_bin),
            ),
            ConfirmReconfigureOutcome::Confirmed
        );
        assert_eq!(
            confirm_transport_reconfigure(
                &dir,
                "AppA",
                ProfilePreset::Wan,
                CongestionAlgorithm::Bbr,
                ProfilePreset::Slow,
                CongestionAlgorithm::Bbr,
                1,
                &["appB".to_string()],
                Some(&no_bin),
            ),
            ConfirmReconfigureOutcome::Declined
        );
        assert_eq!(
            confirm_transport_reconfigure(
                &dir,
                "AppA",
                ProfilePreset::Wan,
                CongestionAlgorithm::Bbr,
                ProfilePreset::Slow,
                CongestionAlgorithm::Bbr,
                1,
                &["appB".to_string()],
                Some(&dir.join("missing.sh")),
            ),
            ConfirmReconfigureOutcome::Unavailable
        );

        let notify_log = dir.join("warn-notify.log");
        let mock_notify = dir.join("mock-notify.sh");
        fs::write(
            &mock_notify,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n",
                notify_log.display()
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&mock_notify, fs::Permissions::from_mode(0o755)).unwrap();
        }
        send_warn_notification(
            "Warn Title",
            "Warn Body",
            Some(&mock_notify),
            false,
        );
        let log_txt = fs::read_to_string(&notify_log).unwrap();
        assert!(log_txt.contains("Warn Title"));
        assert!(log_txt.contains("Warn Body"));

        let dlg_log = dir.join("gui-dialog.log");
        let mock_gui = dir.join("mock-gui.sh");
        fs::write(
            &mock_gui,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n",
                dlg_log.display()
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&mock_gui, fs::Permissions::from_mode(0o755)).unwrap();
        }
        show_fatal_error_dialog_inner(&dir, "Fatal Err", "Something broke", Some(&mock_gui));
        for _ in 0..40 {
            if dlg_log.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let dlg_txt = fs::read_to_string(&dlg_log).unwrap();
        assert!(dlg_txt.contains("--show-error-dialog"));
        assert!(dlg_txt.contains("Fatal Err"));
        assert!(dlg_txt.contains("Something broke"));

        let _ = fs::remove_dir_all(&dir);
    }
}
