use std::path::{Path, PathBuf};

pub const DEFAULT_CLIENT_BIN_NAME: &str = "quic-waypipe-client";

fn is_executable_file(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = std::fs::metadata(path) {
            return (meta.permissions().mode() & 0o111) != 0;
        }
        false
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn find_in_path(bin_name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(bin_name);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

/// Resolve the `quic-waypipe-client` executable path using:
/// 1. Explicit `--client-bin` path
/// 2. `QWP_CLIENT_BIN` environment variable
/// 3. Sibling `quic-waypipe-client` next to `quic-waypipe-gui`
/// 4. `quic-waypipe-client` found in `PATH`
/// 5. Fallback `"quic-waypipe-client"`
pub fn resolve_client_bin(explicit: Option<PathBuf>) -> PathBuf {
    resolve_client_bin_with_exe(
        explicit,
        std::env::var("QWP_CLIENT_BIN").ok(),
        std::env::current_exe().ok(),
    )
}

pub fn resolve_client_bin_with_exe(
    explicit: Option<PathBuf>,
    env_override: Option<String>,
    current_exe: Option<PathBuf>,
) -> PathBuf {
    if let Some(p) = explicit {
        let trimmed = p.to_string_lossy().trim().to_string();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }

    if let Some(raw) = env_override {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }

    if let Some(exe) = current_exe {
        if let Some(parent) = exe.parent() {
            let sibling = parent.join(DEFAULT_CLIENT_BIN_NAME);
            if is_executable_file(&sibling) {
                return sibling;
            }
        }
    }

    if let Some(in_path) = find_in_path(DEFAULT_CLIENT_BIN_NAME) {
        return in_path;
    }

    PathBuf::from(DEFAULT_CLIENT_BIN_NAME)
}

/// Check whether a resolved `quic-waypipe-client` binary path points to an executable file.
pub fn is_client_bin_available(path: &Path) -> bool {
    let raw = path.to_string_lossy();
    if raw.trim().is_empty() {
        return false;
    }
    if path.components().count() > 1 || raw.contains('/') {
        is_executable_file(path)
    } else {
        find_in_path(&raw).is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[cfg(unix)]
    #[test]
    fn test_is_client_bin_available_checks_executability() {
        use std::os::unix::fs::PermissionsExt;
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("qwp-cbin-test-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        let exec_bin = dir.join("client-exec");
        let non_exec = dir.join("client-nonexec");
        std::fs::write(&exec_bin, b"#!/bin/sh\n").unwrap();
        std::fs::write(&non_exec, b"#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&exec_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&non_exec, std::fs::Permissions::from_mode(0o644)).unwrap();

        assert!(is_client_bin_available(&exec_bin));
        assert!(!is_client_bin_available(&non_exec));
        assert!(!is_client_bin_available(&dir.join("missing")));
        assert!(!is_client_bin_available(Path::new("")));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
