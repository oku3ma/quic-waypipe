use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use quic_waypipe_core::config::{
    is_allowed_icon_ext, ALLOWED_ICON_EXTENSIONS, DESKTOP_DEVICE_ID_KEY, MAX_REMOTE_ICON_BYTES,
};
use quic_waypipe_core::control::{RemoteAppIcon, RemoteDesktopApp};

/// Default directories scanned on the remote server for `.desktop` application entries.
/// Priority goes from user-local overrides to system-wide directories.
pub fn default_remote_desktop_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(xdg_data_home) = std::env::var("XDG_DATA_HOME") {
        if !xdg_data_home.trim().is_empty() {
            dirs.push(PathBuf::from(xdg_data_home).join("applications"));
        }
    } else if let Ok(home) = std::env::var("HOME") {
        if !home.trim().is_empty() {
            dirs.push(PathBuf::from(home).join(".local/share/applications"));
        }
    }

    if let Ok(xdg_data_dirs) = std::env::var("XDG_DATA_DIRS") {
        for dir in xdg_data_dirs.split(':').filter(|d| !d.trim().is_empty()) {
            dirs.push(PathBuf::from(dir).join("applications"));
        }
    } else {
        dirs.push(PathBuf::from("/usr/local/share/applications"));
        dirs.push(PathBuf::from("/usr/share/applications"));
    }

    dirs.push(PathBuf::from("/var/lib/flatpak/exports/share/applications"));
    dirs.push(PathBuf::from("/var/lib/snapd/desktop/applications"));

    let mut seen = HashSet::new();
    dirs.retain(|d| seen.insert(d.clone()));
    dirs
}

/// Resolve directories to scan, respecting `QWP_DESKTOP_DIRS` (colon-separated) when set.
pub fn remote_desktop_scan_dirs() -> Vec<PathBuf> {
    if let Ok(raw) = std::env::var("QWP_DESKTOP_DIRS") {
        let custom: Vec<PathBuf> = raw
            .split(':')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .collect();
        if !custom.is_empty() {
            return custom;
        }
    }
    default_remote_desktop_dirs()
}

const MAX_DESKTOP_SCAN_DEPTH: usize = 8;

/// Scan the given directories for valid user-facing `.desktop` application entries.
pub fn scan_desktop_directories(dirs: &[PathBuf]) -> Vec<RemoteDesktopApp> {
    let mut by_id: HashMap<String, RemoteDesktopApp> = HashMap::new();
    let mut visited: HashSet<PathBuf> = HashSet::new();
    for dir in dirs {
        if !dir.is_dir() {
            continue;
        }
        if let Ok(canon) = fs::canonicalize(dir) {
            if !visited.insert(canon) {
                continue;
            }
        }
        collect_desktop_files(dir, dir, 0, &mut visited, &mut by_id);
    }

    let mut apps: Vec<RemoteDesktopApp> = by_id.into_values().collect();
    apps.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then_with(|| a.id.cmp(&b.id))
    });
    apps
}

fn collect_desktop_files(
    root: &Path,
    dir: &Path,
    depth: usize,
    visited: &mut HashSet<PathBuf>,
    out: &mut HashMap<String, RemoteDesktopApp>,
) {
    if depth >= MAX_DESKTOP_SCAN_DEPTH {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        let is_dir = if meta.file_type().is_symlink() {
            path.is_dir()
        } else {
            meta.is_dir()
        };
        if is_dir {
            let Ok(canon) = fs::canonicalize(&path) else {
                continue;
            };
            if visited.insert(canon) {
                collect_desktop_files(root, &path, depth + 1, visited, out);
            }
            continue;
        }
        if path.extension().and_then(|e| e.to_str()) != Some("desktop") {
            continue;
        }
        let Ok(rel) = path.strip_prefix(root) else {
            continue;
        };
        let id = rel.to_string_lossy().replace('/', "-");
        // Skip our own generated launcher entries if scanning a shared applications directory.
        if id.starts_with("quic-waypipe-") {
            continue;
        }
        if out.contains_key(&id) {
            continue;
        }
        let Ok(content) = fs::read_to_string(&path) else {
            continue;
        };
        if let Some(app) = parse_desktop_entry(&id, &content) {
            out.insert(id, app);
        }
    }
}

fn active_locale_candidates() -> Vec<String> {
    let raw = std::env::var("LC_ALL")
        .ok()
        .filter(|v| !v.is_empty())
        .or_else(|| std::env::var("LC_MESSAGES").ok().filter(|v| !v.is_empty()))
        .or_else(|| std::env::var("LANG").ok().filter(|v| !v.is_empty()));

    let mut candidates = Vec::new();
    if let Some(loc) = raw {
        let base = loc.split('.').next().unwrap_or(&loc);
        let base = base.split('@').next().unwrap_or(base);
        if !base.is_empty() && base != "C" && base != "POSIX" {
            candidates.push(base.to_string());
            if let Some((lang, _)) = base.split_once('_') {
                if !lang.is_empty() {
                    candidates.push(lang.to_string());
                }
            }
        }
    }
    candidates
}

fn lookup_localized_key(
    props: &HashMap<String, String>,
    base_key: &str,
    locales: &[String],
) -> Option<String> {
    for loc in locales {
        let loc_key = format!("{base_key}[{loc}]");
        if let Some(val) = props.get(&loc_key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    props
        .get(base_key)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Parse one `.desktop` file's `[Desktop Entry]` section into a `RemoteDesktopApp`.
pub fn parse_desktop_entry(id: &str, content: &str) -> Option<RemoteDesktopApp> {
    let mut in_desktop_entry = false;
    let mut props: HashMap<String, String> = HashMap::new();

    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            if in_desktop_entry {
                break;
            }
            if line == "[Desktop Entry]" {
                in_desktop_entry = true;
            }
            continue;
        }
        if !in_desktop_entry {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            props.insert(k.trim().to_string(), v.trim().to_string());
        }
    }

    if props.get("Type").map(String::as_str) != Some("Application") {
        return None;
    }
    if props
        .get("NoDisplay")
        .is_some_and(|v| v.eq_ignore_ascii_case("true"))
    {
        return None;
    }
    if props
        .get("Hidden")
        .is_some_and(|v| v.eq_ignore_ascii_case("true"))
    {
        return None;
    }
    if props.contains_key(DESKTOP_DEVICE_ID_KEY) {
        return None;
    }

    let exec_raw = props.get("Exec")?.trim();
    if exec_raw.is_empty() {
        return None;
    }
    let command_args = parse_desktop_exec(exec_raw);
    if command_args.is_empty() {
        return None;
    }

    let locales = active_locale_candidates();
    let name = lookup_localized_key(&props, "Name", &locales)
        .unwrap_or_else(|| id.trim_end_matches(".desktop").to_string());
    let generic_name = lookup_localized_key(&props, "GenericName", &locales);
    let comment = lookup_localized_key(&props, "Comment", &locales);
    let icon = props
        .get("Icon")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let categories = props
        .get("Categories")
        .map(|s| {
            s.split(';')
                .map(str::trim)
                .filter(|c| !c.is_empty())
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default();
    let terminal = props
        .get("Terminal")
        .is_some_and(|v| v.eq_ignore_ascii_case("true"));
    let startup_wm_class = props
        .get("StartupWMClass")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    Some(RemoteDesktopApp {
        id: id.to_string(),
        name,
        generic_name,
        comment,
        exec: exec_raw.to_string(),
        command_args,
        icon,
        categories,
        terminal,
        startup_wm_class,
    })
}

/// Tokenize a Freedesktop `Exec=` line and strip field codes (`%u`, `%U`, `%f`, `%F`, etc.).
pub fn parse_desktop_exec(exec_line: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut in_token = false;
    let mut in_quotes = false;
    let mut chars = exec_line.chars().peekable();

    while let Some(c) = chars.next() {
        if in_quotes {
            match c {
                '"' => {
                    in_quotes = false;
                }
                '\\' => {
                    if let Some(next) = chars.next() {
                        cur.push(next);
                    }
                }
                _ => cur.push(c),
            }
        } else {
            match c {
                '"' => {
                    in_quotes = true;
                    in_token = true;
                }
                '\\' => {
                    in_token = true;
                    if let Some(next) = chars.next() {
                        cur.push(next);
                    }
                }
                c if c.is_whitespace() => {
                    if in_token {
                        tokens.push(std::mem::take(&mut cur));
                        in_token = false;
                    }
                }
                _ => {
                    in_token = true;
                    cur.push(c);
                }
            }
        }
    }
    if in_token {
        tokens.push(cur);
    }

    let mut out = Vec::with_capacity(tokens.len());
    for tok in tokens {
        if matches!(
            tok.as_str(),
            "%f" | "%F" | "%u" | "%U" | "%d" | "%D" | "%n" | "%N" | "%i" | "%c" | "%k" | "%v" | "%m"
        ) {
            continue;
        }
        let cleaned = strip_embedded_field_codes(&tok);
        if !cleaned.is_empty() {
            out.push(cleaned);
        }
    }
    out
}

fn strip_embedded_field_codes(tok: &str) -> String {
    let mut out = String::with_capacity(tok.len());
    let mut chars = tok.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '%' {
            match chars.peek().copied() {
                Some('%') => {
                    chars.next();
                    out.push('%');
                }
                Some(
                    'f' | 'F' | 'u' | 'U' | 'd' | 'D' | 'n' | 'N' | 'i' | 'c' | 'k' | 'v' | 'm',
                ) => {
                    chars.next();
                }
                _ => out.push(c),
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Default directories scanned on the remote server to resolve theme and pixmap icons.
pub fn default_remote_icon_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(xdg_data_home) = std::env::var("XDG_DATA_HOME") {
        if !xdg_data_home.trim().is_empty() {
            dirs.push(PathBuf::from(&xdg_data_home).join("icons"));
        }
    } else if let Ok(home) = std::env::var("HOME") {
        if !home.trim().is_empty() {
            dirs.push(PathBuf::from(&home).join(".local/share/icons"));
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        if !home.trim().is_empty() {
            dirs.push(PathBuf::from(&home).join(".icons"));
        }
    }

    if let Ok(xdg_data_dirs) = std::env::var("XDG_DATA_DIRS") {
        for dir in xdg_data_dirs.split(':').filter(|d| !d.trim().is_empty()) {
            dirs.push(PathBuf::from(dir).join("icons"));
        }
    } else {
        dirs.push(PathBuf::from("/usr/local/share/icons"));
        dirs.push(PathBuf::from("/usr/share/icons"));
    }

    dirs.push(PathBuf::from("/var/lib/flatpak/exports/share/icons"));
    if let Ok(home) = std::env::var("HOME") {
        if !home.trim().is_empty() {
            dirs.push(PathBuf::from(home).join(".local/share/flatpak/exports/share/icons"));
        }
    }
    dirs.push(PathBuf::from("/var/lib/snapd/desktop/icons"));
    dirs.push(PathBuf::from("/usr/share/pixmaps"));
    dirs.push(PathBuf::from("/usr/local/share/pixmaps"));

    let mut seen = HashSet::new();
    dirs.retain(|d| seen.insert(d.clone()));
    dirs
}

/// Resolve icon scan directories, respecting `QWP_ICON_DIRS` (colon-separated) when set.
pub fn remote_icon_scan_dirs() -> Vec<PathBuf> {
    if let Ok(raw) = std::env::var("QWP_ICON_DIRS") {
        let custom: Vec<PathBuf> = raw
            .split(':')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .collect();
        if !custom.is_empty() {
            return custom;
        }
    }
    default_remote_icon_dirs()
}

fn is_valid_icon_file(path: &Path) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let len = meta.len() as usize;
    if len == 0 || len > MAX_REMOTE_ICON_BYTES {
        return None;
    }
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    if is_allowed_icon_ext(&ext) {
        Some(ext)
    } else {
        None
    }
}

fn strip_known_icon_ext(name: &str) -> &str {
    for ext in ALLOWED_ICON_EXTENSIONS {
        if let Some(stem) = name.strip_suffix(&format!(".{ext}")) {
            return stem;
        }
        let upper = format!(".{}", ext.to_ascii_uppercase());
        if let Some(stem) = name.strip_suffix(&upper) {
            return stem;
        }
    }
    name
}

fn parse_size_component(comp: &str) -> Option<u32> {
    let base = comp.split('@').next().unwrap_or(comp);
    let scale = if comp.contains("@2x") {
        2u32
    } else if comp.contains("@3x") {
        3u32
    } else {
        1u32
    };
    let (w, h) = base.split_once('x')?;
    let w_val: u32 = w.parse().ok()?;
    let h_val: u32 = h.parse().ok()?;
    Some(w_val.min(h_val).saturating_mul(scale))
}

fn score_icon_candidate(
    rel_components: &[String],
    ext: &str,
    is_pixmap_dir: bool,
) -> (u8, u8, u32) {
    let is_apps_or_pixmap = if is_pixmap_dir
        || rel_components
            .iter()
            .any(|c| c.eq_ignore_ascii_case("apps"))
    {
        1
    } else {
        0
    };

    let theme_rank = if is_pixmap_dir && rel_components.len() == 1 {
        60
    } else {
        match rel_components.first().map(String::as_str) {
            Some("hicolor") => 100,
            Some("Adwaita" | "breeze" | "Yaru" | "Papirus" | "gnome" | "elementary") => 80,
            Some(_) => 50,
            None => 60,
        }
    };

    let is_scalable = rel_components
        .iter()
        .any(|c| c.eq_ignore_ascii_case("scalable"));
    let parsed_size = rel_components
        .iter()
        .find_map(|c| parse_size_component(c))
        .unwrap_or(if is_pixmap_dir { 128 } else { 64 });

    let format_score = match ext {
        "svg" if is_scalable => 11_000,
        "svg" => 10_000,
        "svgz" => 9_000,
        "png" => 1_000 + parsed_size.min(4096),
        "webp" => 800 + parsed_size.min(4096),
        _ => 500 + parsed_size.min(4096),
    };

    (is_apps_or_pixmap, theme_rank, format_score)
}

fn collect_matching_theme_icons(
    base_dir: &Path,
    cur_dir: &Path,
    depth: usize,
    stem: &str,
    is_pixmap_dir: bool,
    best: &mut Option<((u8, u8, u32), PathBuf)>,
) {
    if depth > 4 {
        return;
    }
    let Ok(entries) = fs::read_dir(cur_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if depth < 4 {
                collect_matching_theme_icons(
                    base_dir,
                    &path,
                    depth + 1,
                    stem,
                    is_pixmap_dir,
                    best,
                );
            }
            continue;
        }
        let Some(file_stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if file_stem != stem {
            continue;
        }
        let Some(ext) = is_valid_icon_file(&path) else {
            continue;
        };
        let Ok(rel) = path.strip_prefix(base_dir) else {
            continue;
        };
        let rel_components: Vec<String> = rel
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect();
        let score = score_icon_candidate(&rel_components, &ext, is_pixmap_dir);
        if best
            .as_ref()
            .is_none_or(|(best_score, _)| score > *best_score)
        {
            *best = Some((score, path));
        }
    }
}

/// Resolve a `.desktop` `Icon=` value (absolute path or icon theme name) to an existing icon file.
pub fn resolve_remote_icon_path(icon_spec: &str, icon_dirs: &[PathBuf]) -> Option<PathBuf> {
    let trimmed = icon_spec.trim();
    if trimmed.is_empty() {
        return None;
    }
    let spec_path = Path::new(trimmed);
    if spec_path.is_absolute() {
        if is_valid_icon_file(spec_path).is_some() {
            return Some(spec_path.to_path_buf());
        }
        return None;
    }

    let stem = strip_known_icon_ext(trimmed);
    let mut best: Option<((u8, u8, u32), PathBuf)> = None;
    for dir in icon_dirs {
        if !dir.is_dir() {
            continue;
        }
        let is_pixmap_dir = dir
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case("pixmaps"));
        collect_matching_theme_icons(dir, dir, 0, stem, is_pixmap_dir, &mut best);
    }
    best.map(|(_, path)| path)
}

/// Load and Base64-encode a remote application's icon file if found and within size limits.
pub fn load_remote_app_icon(icon_spec: &str, icon_dirs: &[PathBuf]) -> Option<RemoteAppIcon> {
    let path = resolve_remote_icon_path(icon_spec, icon_dirs)?;
    let ext = is_valid_icon_file(&path)?;
    let bytes = fs::read(&path).ok()?;
    if bytes.is_empty() || bytes.len() > MAX_REMOTE_ICON_BYTES {
        return None;
    }
    Some(RemoteAppIcon::from_bytes(ext, &bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn test_scan_desktop_directories_handles_symlink_loops() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("qwp-desktop-loop-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        fs::write(
            root.join("app.desktop"),
            "[Desktop Entry]\nType=Application\nName=LoopTest\nExec=xterm\n",
        )
        .unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&root, root.join("loop")).unwrap();

        let apps = scan_desktop_directories(std::slice::from_ref(&root));
        assert_eq!(apps.len(), 1);
        assert_eq!(apps[0].id, "app.desktop");
        let _ = fs::remove_dir_all(&root);
    }
}
