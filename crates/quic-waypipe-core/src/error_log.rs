use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tracing::warn;

pub const ERROR_LOGS_FILENAME: &str = "error-logs.json";
pub const ERROR_LOGS_LOCK_FILENAME: &str = ".error-logs.json.lock";
pub const MAX_ERROR_LOG_ENTRIES: usize = 500;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ErrorLogLevel {
    Warn,
    Error,
}

impl ErrorLogLevel {
    pub fn as_upper_str(self) -> &'static str {
        match self {
            Self::Warn => "WARN",
            Self::Error => "ERROR",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorLogEntry {
    pub id: u64,
    pub timestamp_unix_ms: u64,
    pub level: ErrorLogLevel,
    pub component: String,
    pub source: String,
    pub title: String,
    pub message: String,
    #[serde(default)]
    pub device_id: Option<String>,
    #[serde(default)]
    pub app_id: Option<String>,
    pub pid: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ErrorLogFile {
    pub next_id: u64,
    pub entries: Vec<ErrorLogEntry>,
}

fn current_unix_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

impl ErrorLogFile {
    pub fn path(config_dir: &Path) -> PathBuf {
        config_dir.join(ERROR_LOGS_FILENAME)
    }

    pub fn file_mtime(config_dir: &Path) -> Option<SystemTime> {
        fs::metadata(Self::path(config_dir))
            .ok()
            .and_then(|meta| meta.modified().ok())
    }

    pub fn load_or_default(config_dir: &Path) -> Self {
        let path = Self::path(config_dir);
        let raw = match fs::read_to_string(&path) {
            Ok(s) => s,
            Err(err) if err.kind() == ErrorKind::NotFound => return Self::default(),
            Err(err) => {
                warn!(path = %path.display(), error = %err, "failed reading error log JSON; falling back to empty");
                return Self::default();
            }
        };
        match serde_json::from_str(&raw) {
            Ok(parsed) => parsed,
            Err(err) => {
                warn!(path = %path.display(), error = %err, "corrupt error log JSON; falling back to empty");
                Self::default()
            }
        }
    }

    fn save_unlocked(&self, config_dir: &Path) -> Result<()> {
        fs::create_dir_all(config_dir).with_context(|| {
            format!(
                "failed to create config directory {}",
                config_dir.display()
            )
        })?;
        let path = Self::path(config_dir);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp_path = config_dir.join(format!(
            ".{ERROR_LOGS_FILENAME}.{}-{nanos}-{seq}.tmp",
            std::process::id()
        ));
        let json = serde_json::to_string_pretty(self)
            .context("failed to serialize error log file")?;
        if let Err(err) = fs::write(&tmp_path, json) {
            let _ = fs::remove_file(&tmp_path);
            return Err(err).with_context(|| format!("failed to write {}", tmp_path.display()));
        }
        if let Err(err) = fs::rename(&tmp_path, &path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(err).with_context(|| format!("failed to persist {}", path.display()));
        }
        Ok(())
    }
}

fn open_error_logs_lock_file(config_dir: &Path) -> Result<fs::File> {
    fs::create_dir_all(config_dir).with_context(|| {
        format!(
            "failed to create config directory {}",
            config_dir.display()
        )
    })?;
    let lock_path = config_dir.join(ERROR_LOGS_LOCK_FILENAME);
    let mut opts = fs::OpenOptions::new();
    opts.create(true).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(&lock_path)
        .with_context(|| format!("failed to open error log lock {}", lock_path.display()))
}

fn with_error_logs_lock<T, F>(config_dir: &Path, op: F) -> Result<T>
where
    F: FnOnce() -> Result<T>,
{
    let lock_file = open_error_logs_lock_file(config_dir)?;
    lock_file.lock().with_context(|| {
        format!(
            "failed to acquire error log lock {}",
            config_dir.join(ERROR_LOGS_LOCK_FILENAME).display()
        )
    })?;
    let res = op();
    drop(lock_file);
    res
}

/// Atomically append one error/warning entry to `<config_dir>/error-logs.json`, rotating
/// older entries past [`MAX_ERROR_LOG_ENTRIES`].
#[allow(clippy::too_many_arguments)]
pub fn append_error_log(
    config_dir: &Path,
    level: ErrorLogLevel,
    component: &str,
    source: &str,
    title: &str,
    message: &str,
    device_id: Option<&str>,
    app_id: Option<&str>,
) -> Result<ErrorLogEntry> {
    with_error_logs_lock(config_dir, || {
        let mut store = ErrorLogFile::load_or_default(config_dir);
        let max_existing = store.entries.iter().map(|e| e.id).max().unwrap_or(0);
        let next_id = store.next_id.max(max_existing).saturating_add(1);
        store.next_id = next_id;

        let entry = ErrorLogEntry {
            id: next_id,
            timestamp_unix_ms: current_unix_millis(),
            level,
            component: component.to_string(),
            source: source.to_string(),
            title: title.to_string(),
            message: message.to_string(),
            device_id: device_id.map(ToString::to_string),
            app_id: app_id.map(ToString::to_string),
            pid: std::process::id(),
        };
        store.entries.push(entry.clone());
        if store.entries.len() > MAX_ERROR_LOG_ENTRIES {
            let excess = store.entries.len() - MAX_ERROR_LOG_ENTRIES;
            store.entries.drain(..excess);
        }
        store.save_unlocked(config_dir)?;
        Ok(entry)
    })
}

/// Format a single error/warning line for `stderr`.
pub fn format_stderr_error_line(
    level: ErrorLogLevel,
    component: &str,
    source: &str,
    title: &str,
    message: &str,
) -> String {
    let lvl = level.as_upper_str();
    let t = title.trim();
    let m = message.trim();
    match (t.is_empty(), m.is_empty()) {
        (false, false) => format!("[{lvl}][{component}/{source}] {t}: {m}"),
        (false, true) => format!("[{lvl}][{component}/{source}] {t}"),
        (true, false) => format!("[{lvl}][{component}/{source}] {m}"),
        (true, true) => format!("[{lvl}][{component}/{source}]"),
    }
}

/// Write a WARN or ERROR simultaneously to `stderr` AND `<config_dir>/error-logs.json`.
/// Never panics or aborts the caller if the JSON file cannot be written.
#[allow(clippy::too_many_arguments)]
pub fn record_error_log_and_stderr(
    config_dir: &Path,
    level: ErrorLogLevel,
    component: &str,
    source: &str,
    title: &str,
    message: &str,
    device_id: Option<&str>,
    app_id: Option<&str>,
) -> Option<ErrorLogEntry> {
    let line = format_stderr_error_line(level, component, source, title, message);
    eprintln!("{line}");
    match append_error_log(
        config_dir,
        level,
        component,
        source,
        title,
        message,
        device_id,
        app_id,
    ) {
        Ok(entry) => Some(entry),
        Err(err) => {
            eprintln!(
                "[WARN][{component}/error_log] failed writing {}: {err:#}",
                ErrorLogFile::path(config_dir).display()
            );
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(prefix: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{nanos}-{seq}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn test_error_log_roundtrip_and_rotation() {
        let dir = temp_dir("qwp-errlog-rot");

        for i in 1..=(MAX_ERROR_LOG_ENTRIES + 25) {
            let entry = append_error_log(
                &dir,
                if i % 2 == 0 {
                    ErrorLogLevel::Error
                } else {
                    ErrorLogLevel::Warn
                },
                "client",
                "waypipe",
                &format!("title-{i}"),
                &format!("msg-{i}"),
                Some("dev1"),
                Some("app1.desktop"),
            )
            .unwrap();
            assert_eq!(entry.id, i as u64);
        }

        let loaded = ErrorLogFile::load_or_default(&dir);
        assert_eq!(loaded.entries.len(), MAX_ERROR_LOG_ENTRIES);
        assert_eq!(loaded.entries.first().unwrap().id, 26);
        assert_eq!(
            loaded.entries.last().unwrap().id,
            (MAX_ERROR_LOG_ENTRIES + 25) as u64
        );
        assert_eq!(loaded.next_id, (MAX_ERROR_LOG_ENTRIES + 25) as u64);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_error_log_concurrent_writes_and_corrupt_recovery() {
        let dir = temp_dir("qwp-errlog-conc");

        fs::write(ErrorLogFile::path(&dir), "{invalid json").unwrap();
        let recovered = ErrorLogFile::load_or_default(&dir);
        assert!(recovered.entries.is_empty());

        let mut handles = Vec::new();
        for t in 0..8 {
            let d = dir.clone();
            handles.push(std::thread::spawn(move || {
                for j in 0..10 {
                    append_error_log(
                        &d,
                        ErrorLogLevel::Warn,
                        "server",
                        "audio",
                        &format!("t{t}-{j}"),
                        "concurrent message",
                        None,
                        None,
                    )
                    .unwrap();
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }

        let loaded = ErrorLogFile::load_or_default(&dir);
        assert_eq!(loaded.entries.len(), 80);
        let ids: Vec<u64> = loaded.entries.iter().map(|e| e.id).collect();
        assert_eq!(ids, (1..=80).collect::<Vec<u64>>());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_record_error_log_and_stderr_handles_unwritable_dir() {
        let dir = temp_dir("qwp-errlog-ro");
        let blocker = dir.join("not-a-dir");
        fs::write(&blocker, b"file").unwrap();

        let res = record_error_log_and_stderr(
            &blocker,
            ErrorLogLevel::Error,
            "gui",
            "startup",
            "Startup Error",
            "cannot write",
            None,
            None,
        );
        assert!(res.is_none());

        let _ = fs::remove_dir_all(&dir);
    }
}
