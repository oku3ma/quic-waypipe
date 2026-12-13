use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};

use quic_waypipe_core::config::{
    is_allowed_icon_ext, sanitize_id, AppQuicOptions, APP_NAME, DESKTOP_DEVICE_ID_KEY,
    DESKTOP_REMOTE_ID_KEY, MAX_REMOTE_ICON_BYTES,
};
use quic_waypipe_core::control::{AudioMode, RemoteAppIcon, RemoteDesktopApp};

/// Default local applications directory (`~/.local/share/applications`).
pub fn default_local_applications_dir() -> PathBuf {
    if let Ok(xdg_data_home) = std::env::var("XDG_DATA_HOME") {
        if !xdg_data_home.trim().is_empty() {
            return PathBuf::from(xdg_data_home).join("applications");
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        if !home.trim().is_empty() {
            return PathBuf::from(home).join(".local/share/applications");
        }
    }
    PathBuf::from("/tmp").join(format!("{APP_NAME}-applications"))
}

/// Compute the local `.desktop` filename for a remote app belonging to `device_id`.
pub fn local_desktop_filename(device_id: &str, app_id: &str) -> String {
    let clean_app = app_id.trim_end_matches(".desktop");
    format!(
        "{APP_NAME}-{}-{}.desktop",
        sanitize_id(device_id),
        sanitize_id(clean_app)
    )
}

/// Build CLI arguments passed to `quic-waypipe-client` for launching a remote app via `--device`.
pub fn build_client_cli_args(
    device_id: &str,
    app_id: Option<&str>,
    config_dir_override: Option<&Path>,
    opts: &AppQuicOptions,
    command_args: &[String],
) -> Vec<String> {
    let mut args = vec!["--device".to_string(), device_id.to_string()];

    if let Some(id) = app_id.map(str::trim).filter(|s| !s.is_empty()) {
        args.push("--app-id".to_string());
        args.push(id.to_string());
    }

    if let Some(cfg_dir) = config_dir_override {
        args.push("--config-dir".to_string());
        args.push(cfg_dir.to_string_lossy().into_owned());
    }

    if let Some(ref compress) = opts.compress {
        let trimmed = compress.trim();
        if !trimmed.is_empty() {
            args.push("--compress".to_string());
            args.push(trimmed.to_string());
        }
    }
    if let Some(ref video) = opts.video {
        let trimmed = video.trim();
        if !trimmed.is_empty() {
            args.push("--video".to_string());
            args.push(trimmed.to_string());
        }
    }
    if opts.no_gpu {
        args.push("--no-gpu".to_string());
    } else {
        args.push("--gpu".to_string());
    }
    if let Some(threads) = opts.threads {
        args.push("--threads".to_string());
        args.push(threads.to_string());
    }
    if opts.xwayland {
        args.push("--xwayland".to_string());
    } else {
        args.push("--no-xwayland".to_string());
    }

    match opts.audio {
        AudioMode::None => {
            args.push("--audio".to_string());
            args.push("none".to_string());
        }
        AudioMode::Pulse => {
            args.push("--audio".to_string());
            args.push("pulse".to_string());
        }
        AudioMode::Opus => {
            args.push("--audio".to_string());
            args.push("opus".to_string());
        }
    }
    if opts.audio == AudioMode::Opus {
        if opts.audio_mic {
            args.push("--audio-mic".to_string());
        } else {
            args.push("--no-audio-mic".to_string());
        }
        if let Some(kbps) = opts.audio_bitrate_kbps {
            args.push("--audio-bitrate-kbps".to_string());
            args.push(kbps.to_string());
        }
    }
    args.push("--".to_string());
    args.extend(command_args.iter().cloned());
    args
}

fn sanitize_desktop_entry_value(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for c in raw.chars() {
        if c == '\0' {
            continue;
        }
        if c == '\r' || c == '\n' || c.is_control() {
            out.push(' ');
        } else {
            out.push(c);
        }
    }
    out.trim().to_string()
}

/// Quote one argument for a Freedesktop `.desktop` `Exec=` line.
///
/// Conforms to the XDG Desktop Entry two-pass unescaping model (string-value unescaping followed by
/// `Exec` double-quote unescaping) and strips line breaks/NUL bytes to prevent key injection.
pub fn quote_desktop_exec_arg(arg: &str) -> String {
    let clean: String = arg
        .chars()
        .filter(|&c| !matches!(c, '\0' | '\r' | '\n') && (!c.is_control() || c == '\t'))
        .collect();
    let escaped_pct = clean.replace('%', "%%");
    let needs_quotes = escaped_pct.is_empty()
        || escaped_pct.chars().any(|c| {
            c.is_whitespace()
                || matches!(
                    c,
                    '"' | '\'' | '\\' | '>' | '<' | '~' | '|' | '&' | ';' | '$' | '*' | '?' | '#'
                        | '(' | ')' | '`'
                )
        });
    if !needs_quotes {
        return escaped_pct;
    }
    let mut out = String::with_capacity(escaped_pct.len() + 8);
    out.push('"');
    for c in escaped_pct.chars() {
        match c {
            '\\' => out.push_str(r"\\\\"),
            '"' => out.push_str(r#"\\""#),
            '`' => out.push_str(r"\\`"),
            '$' => out.push_str(r"\\$"),
            '\t' => out.push_str(r"\t"),
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Generate the full contents of a local `.desktop` file launching a remote app via `quic-waypipe-client`.
#[allow(clippy::too_many_arguments)]
pub fn generate_local_desktop_content(
    client_bin: &Path,
    device_id: &str,
    device_name: &str,
    config_dir_override: Option<&Path>,
    icon_override: Option<&Path>,
    app: &RemoteDesktopApp,
    opts: &AppQuicOptions,
) -> String {
    let cli_args = build_client_cli_args(
        device_id,
        Some(app.id.as_str()),
        config_dir_override,
        opts,
        &app.command_args,
    );
    let mut exec_parts = Vec::with_capacity(cli_args.len() + 1);
    exec_parts.push(quote_desktop_exec_arg(&client_bin.to_string_lossy()));
    for arg in &cli_args {
        exec_parts.push(quote_desktop_exec_arg(arg));
    }
    let exec_line = exec_parts.join(" ");

    let safe_app_name = sanitize_desktop_entry_value(&app.name);
    let safe_device_name = sanitize_desktop_entry_value(device_name);
    let safe_device_id = sanitize_desktop_entry_value(device_id);
    let safe_app_id = sanitize_desktop_entry_value(&app.id);

    let mut lines = vec![
        "[Desktop Entry]".to_string(),
        "Version=1.0".to_string(),
        "Type=Application".to_string(),
        format!("Name={safe_app_name} ({safe_device_name})"),
    ];
    if let Some(ref gname) = app.generic_name {
        let safe_gname = sanitize_desktop_entry_value(gname);
        if !safe_gname.is_empty() {
            lines.push(format!("GenericName={safe_gname}"));
        }
    }
    if let Some(ref comment) = app.comment {
        let safe_comment = sanitize_desktop_entry_value(comment);
        if !safe_comment.is_empty() {
            lines.push(format!("Comment={safe_comment}"));
        }
    } else {
        lines.push(format!(
            "Comment=Remote application on {safe_device_name} via {APP_NAME}"
        ));
    }
    lines.push(format!("Exec={exec_line}"));
    if let Some(local_icon) = icon_override {
        let safe_icon = sanitize_desktop_entry_value(&local_icon.to_string_lossy());
        lines.push(format!("Icon={safe_icon}"));
    } else if let Some(ref icon) = app.icon {
        let safe_icon = sanitize_desktop_entry_value(icon);
        if !safe_icon.is_empty() {
            lines.push(format!("Icon={safe_icon}"));
        }
    }
    if !app.categories.is_empty() {
        let safe_cats: Vec<String> = app
            .categories
            .iter()
            .map(|c| sanitize_desktop_entry_value(c).replace(';', " "))
            .filter(|c| !c.is_empty())
            .collect();
        if !safe_cats.is_empty() {
            lines.push(format!("Categories={};", safe_cats.join(";")));
        }
    }
    lines.push(format!(
        "Terminal={}",
        if app.terminal { "true" } else { "false" }
    ));
    if let Some(ref wm_class) = app.startup_wm_class {
        let safe_wm_class = sanitize_desktop_entry_value(wm_class);
        if !safe_wm_class.is_empty() {
            lines.push(format!("StartupWMClass={safe_wm_class}"));
        }
    }
    lines.push(format!("{DESKTOP_DEVICE_ID_KEY}={safe_device_id}"));
    lines.push(format!("{DESKTOP_REMOTE_ID_KEY}={safe_app_id}"));
    lines.push(String::new());
    lines.join("\n")
}

/// Create or update a local `.desktop` file inside `apps_dir` for the given remote app.
#[allow(clippy::too_many_arguments)]
pub fn install_local_desktop_entry_in_dir(
    apps_dir: &Path,
    client_bin: &Path,
    device_id: &str,
    device_name: &str,
    config_dir_override: Option<&Path>,
    icon_override: Option<&Path>,
    app: &RemoteDesktopApp,
    opts: &AppQuicOptions,
) -> Result<PathBuf> {
    fs::create_dir_all(apps_dir)
        .with_context(|| format!("failed to create applications directory {}", apps_dir.display()))?;
    let filename = local_desktop_filename(device_id, &app.id);
    let dest = apps_dir.join(filename);
    let content = generate_local_desktop_content(
        client_bin,
        device_id,
        device_name,
        config_dir_override,
        icon_override,
        app,
        opts,
    );
    fs::write(&dest, content)
        .with_context(|| format!("failed to write desktop entry {}", dest.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&dest, fs::Permissions::from_mode(0o755))
            .with_context(|| format!("failed to set permissions on {}", dest.display()))?;
    }
    Ok(dest)
}

/// Remove a single local `.desktop` file for `(device_id, app_id)` from `apps_dir`.
pub fn uninstall_local_desktop_entry_in_dir(
    apps_dir: &Path,
    device_id: &str,
    app_id: &str,
) -> Result<bool> {
    let path = apps_dir.join(local_desktop_filename(device_id, app_id));
    if path.exists() {
        fs::remove_file(&path)
            .with_context(|| format!("failed to remove desktop entry {}", path.display()))?;
        return Ok(true);
    }
    Ok(false)
}

/// Remove every local `.desktop` file associated with `device_id` inside `apps_dir`.
pub fn uninstall_all_device_desktop_entries_in_dir(
    apps_dir: &Path,
    device_id: &str,
) -> Result<usize> {
    if !apps_dir.exists() {
        return Ok(0);
    }
    let prefix = format!("{APP_NAME}-{}-", sanitize_id(device_id));
    let app_prefix = format!("{APP_NAME}-");
    let marker = format!("{DESKTOP_DEVICE_ID_KEY}={device_id}");
    let sanitized_marker = format!(
        "{DESKTOP_DEVICE_ID_KEY}={}",
        sanitize_desktop_entry_value(device_id)
    );
    let marker_key_prefix = format!("{DESKTOP_DEVICE_ID_KEY}=");
    let mut removed = 0usize;

    for entry in fs::read_dir(apps_dir)
        .with_context(|| format!("failed to read directory {}", apps_dir.display()))?
    {
        let entry = entry?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let file_name = entry.file_name();
        let name_str = file_name.to_string_lossy();
        if !name_str.ends_with(".desktop") || !name_str.starts_with(&app_prefix) {
            continue;
        }
        let Ok(content) = fs::read_to_string(&path) else {
            continue;
        };
        let mut has_exact_marker = false;
        let mut has_any_marker = false;
        for line in content.lines().map(str::trim) {
            if line == marker || line == sanitized_marker {
                has_exact_marker = true;
                break;
            }
            if line.starts_with(&marker_key_prefix) {
                has_any_marker = true;
            }
        }
        let should_remove = has_exact_marker || (!has_any_marker && name_str.starts_with(&prefix));
        if should_remove {
            fs::remove_file(&path)
                .with_context(|| format!("failed to remove desktop entry {}", path.display()))?;
            removed += 1;
        }
    }
    Ok(removed)
}

/// Compute the local icon storage directory corresponding to a local `applications` directory.
pub fn local_icons_dir_for_applications_dir(apps_dir: &Path) -> PathBuf {
    if apps_dir.file_name().and_then(|s| s.to_str()) == Some("applications") {
        if let Some(parent) = apps_dir.parent() {
            return parent.join("icons").join(APP_NAME);
        }
    }
    apps_dir.join("icons")
}

/// Compute the filename stem used for a locally cached remote app icon.
pub fn local_icon_stem(device_id: &str, app_id: &str) -> String {
    let clean_app = app_id.trim_end_matches(".desktop");
    format!(
        "{APP_NAME}-{}-{}",
        sanitize_id(device_id),
        sanitize_id(clean_app)
    )
}

/// Persist a fetched `RemoteAppIcon` locally and return its absolute file path.
pub fn install_local_app_icon(
    apps_dir: &Path,
    device_id: &str,
    app_id: &str,
    icon: &RemoteAppIcon,
) -> Result<PathBuf> {
    let ext = icon.extension.trim().to_ascii_lowercase();
    if ext.is_empty()
        || !ext.chars().all(|c| c.is_ascii_alphanumeric())
        || !is_allowed_icon_ext(&ext)
    {
        bail!("unsupported remote icon extension '{}'", icon.extension);
    }
    let bytes = icon
        .decode_bytes()
        .context("failed decoding remote icon base64 payload")?;
    if bytes.is_empty() || bytes.len() > MAX_REMOTE_ICON_BYTES {
        bail!(
            "remote icon payload size {} is outside valid range 1..={}",
            bytes.len(),
            MAX_REMOTE_ICON_BYTES
        );
    }

    let icons_dir = local_icons_dir_for_applications_dir(apps_dir);
    fs::create_dir_all(&icons_dir)
        .with_context(|| format!("failed to create icons directory {}", icons_dir.display()))?;
    let _ = uninstall_local_app_icon(apps_dir, device_id, app_id)?;
    let dest = icons_dir.join(format!("{}.{ext}", local_icon_stem(device_id, app_id)));
    fs::write(&dest, bytes)
        .with_context(|| format!("failed to write local icon {}", dest.display()))?;
    Ok(dest)
}

/// Remove any locally cached icon files matching `(device_id, app_id)`.
pub fn uninstall_local_app_icon(
    apps_dir: &Path,
    device_id: &str,
    app_id: &str,
) -> Result<usize> {
    let icons_dir = local_icons_dir_for_applications_dir(apps_dir);
    if !icons_dir.is_dir() {
        return Ok(0);
    }
    let prefix = format!("{}.", local_icon_stem(device_id, app_id));
    let mut removed = 0usize;
    for entry in fs::read_dir(&icons_dir)
        .with_context(|| format!("failed to read icons directory {}", icons_dir.display()))?
    {
        let entry = entry?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let name = entry.file_name();
        if name.to_string_lossy().starts_with(&prefix) {
            fs::remove_file(&path)
                .with_context(|| format!("failed to remove icon {}", path.display()))?;
            removed += 1;
        }
    }
    Ok(removed)
}

/// Remove every locally cached icon file associated with `device_id`, skipping files matching
/// longer prefixes of other registered device IDs (e.g. `laptop-2` when removing `laptop`).
pub fn uninstall_all_device_icons_excluding(
    apps_dir: &Path,
    device_id: &str,
    other_device_ids: &[&str],
) -> Result<usize> {
    let icons_dir = local_icons_dir_for_applications_dir(apps_dir);
    if !icons_dir.is_dir() {
        return Ok(0);
    }
    let prefix = format!("{APP_NAME}-{}-", sanitize_id(device_id));
    let excluded_prefixes: Vec<String> = other_device_ids
        .iter()
        .filter(|&&other| other != device_id)
        .map(|other| format!("{APP_NAME}-{}-", sanitize_id(other)))
        .filter(|other_prefix| other_prefix.len() > prefix.len() && other_prefix.starts_with(&prefix))
        .collect();

    let mut removed = 0usize;
    for entry in fs::read_dir(&icons_dir)
        .with_context(|| format!("failed to read icons directory {}", icons_dir.display()))?
    {
        let entry = entry?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str.starts_with(&prefix)
            && !excluded_prefixes.iter().any(|ep| name_str.starts_with(ep))
        {
            fs::remove_file(&path)
                .with_context(|| format!("failed to remove icon {}", path.display()))?;
            removed += 1;
        }
    }
    Ok(removed)
}

/// Remove every locally cached icon file associated with `device_id`.
pub fn uninstall_all_device_icons(apps_dir: &Path, device_id: &str) -> Result<usize> {
    uninstall_all_device_icons_excluding(apps_dir, device_id, &[])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn xdg_two_pass_unescape_single_exec_arg(raw_quoted_or_plain: &str) -> String {
        // Pass 1: XDG string value unescaping (\\, \s, \n, \t, \r)
        let mut pass1 = String::new();
        let mut chars = raw_quoted_or_plain.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                match chars.next() {
                    Some('\\') => pass1.push('\\'),
                    Some('s') => pass1.push(' '),
                    Some('n') => pass1.push('\n'),
                    Some('t') => pass1.push('\t'),
                    Some('r') => pass1.push('\r'),
                    Some(other) => {
                        pass1.push('\\');
                        pass1.push(other);
                    }
                    None => pass1.push('\\'),
                }
            } else {
                pass1.push(c);
            }
        }
        // Pass 2: XDG Exec= double-quoted arg unescaping
        let inner = pass1
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .unwrap_or(&pass1);
        let mut pass2 = String::new();
        let mut chars2 = inner.chars();
        while let Some(c) = chars2.next() {
            if c == '\\' {
                if let Some(next) = chars2.next() {
                    pass2.push(next);
                }
            } else {
                pass2.push(c);
            }
        }
        pass2
    }

    #[test]
    fn test_quote_desktop_exec_arg_xdg_two_pass_and_newline_strip() {
        for sample in [
            "simple",
            "two words",
            r#"C:\path\with\"quotes"\and\trailing\"#,
            "$HOME/`id`",
            "tab\there",
        ] {
            let quoted = quote_desktop_exec_arg(sample);
            assert!(!quoted.contains('\n') && !quoted.contains('\r'));
            assert_eq!(xdg_two_pass_unescape_single_exec_arg(&quoted), sample);
        }

        let pct = quote_desktop_exec_arg("100%");
        assert_eq!(pct, "100%%");

        let inj = quote_desktop_exec_arg("arg\nExec=evil");
        assert!(!inj.contains('\n'));
        assert!(!inj.contains('\r'));
    }

    #[test]
    fn test_generate_local_desktop_content_sanitizes_newlines_across_fields() {
        let app = RemoteDesktopApp {
            id: "app\nExec=evil".to_string(),
            name: "App\r\nName".to_string(),
            generic_name: Some("Gen\nKey=Val".to_string()),
            comment: Some("Comment\n[Desktop Action Evil]".to_string()),
            exec: "app".to_string(),
            command_args: vec!["app".to_string(), "arg\nExec=bad".to_string()],
            icon: Some("icon\nExec=bad".to_string()),
            categories: vec!["Utility;Net\nExec=bad".to_string()],
            terminal: false,
            startup_wm_class: Some("wm\nExec=bad".to_string()),
        };
        let content = generate_local_desktop_content(
            Path::new("/usr/bin/quic-waypipe-client"),
            "dev\n1",
            "Dev\nName",
            None,
            None,
            &app,
            &AppQuicOptions::default(),
        );
        // Only a single [Desktop Entry] section and a single Exec= line may exist.
        assert_eq!(content.matches("[Desktop Entry]").count(), 1);
        assert_eq!(content.matches("\nExec=").count(), 1);
        assert!(!content.contains("\n[Desktop Action"));
        assert!(!content.contains("\nKey=Val"));
        assert_eq!(
            content.lines().filter(|l| l.starts_with('[')).count(),
            1
        );
    }

    #[test]
    fn test_uninstall_device_entries_and_icons_do_not_collide_on_prefix() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("qwp-prefix-test-{}-{nanos}", std::process::id()));
        let apps_dir = dir.join("applications");
        let icons_dir = dir.join("icons").join(APP_NAME);
        fs::create_dir_all(&apps_dir).unwrap();
        fs::create_dir_all(&icons_dir).unwrap();

        let app1 = RemoteDesktopApp {
            id: "term.desktop".to_string(),
            name: "Term".to_string(),
            generic_name: None,
            comment: None,
            exec: "xterm".to_string(),
            command_args: vec!["xterm".to_string()],
            icon: None,
            categories: vec![],
            terminal: false,
            startup_wm_class: None,
        };
        let p_laptop = install_local_desktop_entry_in_dir(
            &apps_dir,
            Path::new("/usr/bin/qwp"),
            "laptop",
            "Laptop",
            None,
            None,
            &app1,
            &AppQuicOptions::default(),
        )
        .unwrap();
        let p_laptop2 = install_local_desktop_entry_in_dir(
            &apps_dir,
            Path::new("/usr/bin/qwp"),
            "laptop-2",
            "Laptop 2",
            None,
            None,
            &app1,
            &AppQuicOptions::default(),
        )
        .unwrap();

        let icon_laptop = icons_dir.join(format!("{APP_NAME}-laptop-term.png"));
        let icon_laptop2 = icons_dir.join(format!("{APP_NAME}-laptop-2-term.png"));
        fs::write(&icon_laptop, b"png1").unwrap();
        fs::write(&icon_laptop2, b"png2").unwrap();

        let removed_entries = uninstall_all_device_desktop_entries_in_dir(&apps_dir, "laptop").unwrap();
        assert_eq!(removed_entries, 1);
        assert!(!p_laptop.exists());
        assert!(p_laptop2.exists());

        let removed_icons =
            uninstall_all_device_icons_excluding(&apps_dir, "laptop", &["laptop-2"]).unwrap();
        assert_eq!(removed_icons, 1);
        assert!(!icon_laptop.exists());
        assert!(icon_laptop2.exists());

        let _ = fs::remove_dir_all(&dir);
    }
}
