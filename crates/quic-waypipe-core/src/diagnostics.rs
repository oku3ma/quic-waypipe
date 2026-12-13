use std::collections::HashMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::control::{VideoErrorKind, VideoErrorSide};

pub const APP_DIAGNOSTICS_FILENAME: &str = "app-diagnostics.json";
pub const APP_DIAGNOSTICS_LOCK_FILENAME: &str = ".app-diagnostics.json.lock";

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum VideoDiagnosticKind {
    VideoInactive {
        buffer_bytes: u64,
    },
    VideoError {
        side: VideoErrorSide,
        kind: VideoErrorKind,
        detail: String,
    },
}

impl VideoDiagnosticKind {
    /// Stable key for comparing whether a new event represents the same diagnostic class
    /// as a previously dismissed warning.
    pub fn same_category(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::VideoInactive { .. }, Self::VideoInactive { .. }) => true,
            (
                Self::VideoError {
                    side: s1, kind: k1, ..
                },
                Self::VideoError {
                    side: s2, kind: k2, ..
                },
            ) => s1 == s2 && k1 == k2,
            _ => false,
        }
    }
}

/// Per-app runtime video diagnostic record (inactive `--video` fallback or `waypipe --video` error).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppVideoDiagnostic {
    pub detected_at_unix: u64,
    pub issue: VideoDiagnosticKind,
    #[serde(default)]
    pub video_spec: Option<String>,
    #[serde(default)]
    pub dismissed: bool,
    #[serde(default)]
    pub last_notified_at_unix: Option<u64>,
}

/// Persistent diagnostics store saved separately from `config.json` to avoid write races
/// between `quic-waypipe-client` and `quic-waypipe-gui`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppDiagnosticsFile {
    /// Keyed by `device_id` -> `app_id` (e.g. `"firefox.desktop"`).
    pub devices: HashMap<String, HashMap<String, AppVideoDiagnostic>>,
}

fn current_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

impl AppDiagnosticsFile {
    pub fn path(config_dir: &Path) -> PathBuf {
        config_dir.join(APP_DIAGNOSTICS_FILENAME)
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
                warn!(path = %path.display(), error = %err, "failed reading app diagnostics JSON; falling back to empty");
                return Self::default();
            }
        };
        match serde_json::from_str(&raw) {
            Ok(parsed) => parsed,
            Err(err) => {
                warn!(path = %path.display(), error = %err, "corrupt app diagnostics JSON; falling back to empty");
                Self::default()
            }
        }
    }

    pub fn save(&self, config_dir: &Path) -> Result<()> {
        with_diagnostics_lock(config_dir, || self.save_unlocked(config_dir))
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
            ".{APP_DIAGNOSTICS_FILENAME}.{}-{nanos}-{seq}.tmp",
            std::process::id()
        ));
        let json = serde_json::to_string_pretty(self)
            .context("failed to serialize app diagnostics")?;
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

    pub fn get(&self, device_id: &str, app_id: &str) -> Option<&AppVideoDiagnostic> {
        self.devices.get(device_id).and_then(|apps| apps.get(app_id))
    }
}

fn open_diagnostics_lock_file(config_dir: &Path) -> Result<fs::File> {
    fs::create_dir_all(config_dir).with_context(|| {
        format!(
            "failed to create config directory {}",
            config_dir.display()
        )
    })?;
    let lock_path = config_dir.join(APP_DIAGNOSTICS_LOCK_FILENAME);
    let mut opts = fs::OpenOptions::new();
    opts.create(true).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(&lock_path)
        .with_context(|| format!("failed to open diagnostics lock {}", lock_path.display()))
}

fn with_diagnostics_lock<T, F>(config_dir: &Path, op: F) -> Result<T>
where
    F: FnOnce() -> Result<T>,
{
    let lock_file = open_diagnostics_lock_file(config_dir)?;
    lock_file.lock().with_context(|| {
        format!(
            "failed to acquire diagnostics lock {}",
            config_dir.join(APP_DIAGNOSTICS_LOCK_FILENAME).display()
        )
    })?;
    let res = op();
    drop(lock_file);
    res
}

fn record_app_diagnostic(
    config_dir: &Path,
    device_id: &str,
    app_id: &str,
    issue: VideoDiagnosticKind,
    video_spec: Option<String>,
) -> Result<bool> {
    with_diagnostics_lock(config_dir, || {
        let mut store = AppDiagnosticsFile::load_or_default(config_dir);
        let now = current_unix_secs();
        let apps = store.devices.entry(device_id.to_string()).or_default();

        let should_notify = match apps.get_mut(app_id) {
            Some(existing) => {
                let same_cat = existing.issue.same_category(&issue);
                existing.detected_at_unix = now;
                existing.issue = issue;
                existing.video_spec = video_spec;
                if existing.dismissed && same_cat {
                    false
                } else {
                    existing.dismissed = false;
                    existing.last_notified_at_unix = Some(now);
                    true
                }
            }
            None => {
                apps.insert(
                    app_id.to_string(),
                    AppVideoDiagnostic {
                        detected_at_unix: now,
                        issue,
                        video_spec,
                        dismissed: false,
                        last_notified_at_unix: Some(now),
                    },
                );
                true
            }
        };

        store.save_unlocked(config_dir)?;
        Ok(should_notify)
    })
}

/// Record an inactive `--video` detection for `(device_id, app_id)` in `app-diagnostics.json`.
///
/// Preserves `dismissed = true` if the user already dismissed the warning for this category.
/// Returns `Ok(true)` if the caller should display a desktop notification.
pub fn record_video_inactive(
    config_dir: &Path,
    device_id: &str,
    app_id: &str,
    buffer_bytes: u64,
    video_spec: Option<String>,
) -> Result<bool> {
    record_app_diagnostic(
        config_dir,
        device_id,
        app_id,
        VideoDiagnosticKind::VideoInactive { buffer_bytes },
        video_spec,
    )
}

/// Record a `waypipe --video` error for `(device_id, app_id)` in `app-diagnostics.json`.
///
/// Preserves `dismissed = true` only if the previously dismissed warning had the same `(side, kind)`.
/// Returns `Ok(true)` if the caller should display a desktop notification.
pub fn record_video_error(
    config_dir: &Path,
    device_id: &str,
    app_id: &str,
    side: VideoErrorSide,
    kind: VideoErrorKind,
    detail: String,
    video_spec: Option<String>,
) -> Result<bool> {
    record_app_diagnostic(
        config_dir,
        device_id,
        app_id,
        VideoDiagnosticKind::VideoError { side, kind, detail },
        video_spec,
    )
}

/// Mark the warning for `(device_id, app_id)` as dismissed so GUI badges and desktop
/// notifications stay suppressed for the same diagnostic category.
pub fn dismiss_app_diagnostic(
    config_dir: &Path,
    device_id: &str,
    app_id: &str,
) -> Result<AppDiagnosticsFile> {
    with_diagnostics_lock(config_dir, || {
        let mut store = AppDiagnosticsFile::load_or_default(config_dir);
        if let Some(entry) = store
            .devices
            .get_mut(device_id)
            .and_then(|apps| apps.get_mut(app_id))
        {
            if !entry.dismissed {
                entry.dismissed = true;
                store.save_unlocked(config_dir)?;
            }
        }
        Ok(store)
    })
}

/// Remove the diagnostic entry for `(device_id, app_id)` (e.g. after applying `--no-gpu`,
/// changing `--video`, or uninstalling the app).
pub fn clear_app_diagnostic(
    config_dir: &Path,
    device_id: &str,
    app_id: &str,
) -> Result<AppDiagnosticsFile> {
    with_diagnostics_lock(config_dir, || {
        let mut store = AppDiagnosticsFile::load_or_default(config_dir);
        let mut changed = false;
        if let Some(apps) = store.devices.get_mut(device_id) {
            if apps.remove(app_id).is_some() {
                changed = true;
            }
            if apps.is_empty() {
                store.devices.remove(device_id);
            }
        }
        if changed {
            store.save_unlocked(config_dir)?;
        }
        Ok(store)
    })
}

/// Remove all diagnostic entries associated with `device_id`.
pub fn clear_device_diagnostics(
    config_dir: &Path,
    device_id: &str,
) -> Result<AppDiagnosticsFile> {
    with_diagnostics_lock(config_dir, || {
        let mut store = AppDiagnosticsFile::load_or_default(config_dir);
        if store.devices.remove(device_id).is_some() {
            store.save_unlocked(config_dir)?;
        }
        Ok(store)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(prefix: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let dir = std::env::temp_dir().join(format!("{prefix}-{}-{nanos}", std::process::id()));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn test_diagnostics_lifecycle_dismiss_and_clear() {
        let dir = TempDirGuard::new("qwp-diag-test");
        let cfg = dir.path();

        // Missing file loads default and has no mtime.
        assert_eq!(AppDiagnosticsFile::file_mtime(cfg), None);
        assert!(AppDiagnosticsFile::load_or_default(cfg).devices.is_empty());

        // Corrupt JSON falls back gracefully.
        fs::write(AppDiagnosticsFile::path(cfg), "{not valid json").unwrap();
        assert!(AppDiagnosticsFile::load_or_default(cfg).devices.is_empty());

        // First recording triggers notification.
        let notify1 = record_video_inactive(
            cfg,
            "dev-1",
            "firefox.desktop",
            9 * 1024 * 1024,
            Some("h264,hw,bpf=250000".to_string()),
        )
        .unwrap();
        assert!(notify1);
        assert!(AppDiagnosticsFile::file_mtime(cfg).is_some());

        let loaded = AppDiagnosticsFile::load_or_default(cfg);
        let entry = loaded.get("dev-1", "firefox.desktop").unwrap();
        assert_eq!(
            entry.issue,
            VideoDiagnosticKind::VideoInactive {
                buffer_bytes: 9 * 1024 * 1024
            }
        );
        assert_eq!(entry.video_spec.as_deref(), Some("h264,hw,bpf=250000"));
        assert!(!entry.dismissed);
        assert!(entry.last_notified_at_unix.is_some());

        // Dismissing keeps entry but suppresses subsequent notifications of the same category.
        let dismissed_store = dismiss_app_diagnostic(cfg, "dev-1", "firefox.desktop").unwrap();
        assert!(dismissed_store
            .get("dev-1", "firefox.desktop")
            .unwrap()
            .dismissed);

        let notify2 = record_video_inactive(
            cfg,
            "dev-1",
            "firefox.desktop",
            12 * 1024 * 1024,
            Some("h264,hw,bpf=250000".to_string()),
        )
        .unwrap();
        assert!(!notify2);
        let after_second = AppDiagnosticsFile::load_or_default(cfg);
        let entry2 = after_second.get("dev-1", "firefox.desktop").unwrap();
        assert!(entry2.dismissed);
        assert_eq!(
            entry2.issue,
            VideoDiagnosticKind::VideoInactive {
                buffer_bytes: 12 * 1024 * 1024
            }
        );

        // Recording a different diagnostic category (VideoError) resets dismissed and re-notifies.
        let notify_err = record_video_error(
            cfg,
            "dev-1",
            "firefox.desktop",
            VideoErrorSide::Server,
            VideoErrorKind::ImageSizeTooSmall,
            "Stream image size 64x64 is too small (< 128x128)".to_string(),
            Some("av1,sw".to_string()),
        )
        .unwrap();
        assert!(notify_err);
        let after_err = AppDiagnosticsFile::load_or_default(cfg);
        let entry_err = after_err.get("dev-1", "firefox.desktop").unwrap();
        assert!(!entry_err.dismissed);
        assert!(matches!(
            entry_err.issue,
            VideoDiagnosticKind::VideoError {
                side: VideoErrorSide::Server,
                kind: VideoErrorKind::ImageSizeTooSmall,
                ..
            }
        ));

        // Dismissing the VideoError suppresses the same (Server, ImageSizeTooSmall) error...
        dismiss_app_diagnostic(cfg, "dev-1", "firefox.desktop").unwrap();
        assert!(!record_video_error(
            cfg,
            "dev-1",
            "firefox.desktop",
            VideoErrorSide::Server,
            VideoErrorKind::ImageSizeTooSmall,
            "Stream image size 32x32 is too small (< 128x128)".to_string(),
            Some("av1,sw".to_string()),
        )
        .unwrap());

        // ...but a different error side/kind re-notifies.
        assert!(record_video_error(
            cfg,
            "dev-1",
            "firefox.desktop",
            VideoErrorSide::Client,
            VideoErrorKind::FormatNotSupported,
            "Video format AV1 at 128x128 is not supported".to_string(),
            Some("av1,hw".to_string()),
        )
        .unwrap());

        // Record second app on same device and second device.
        assert!(record_video_inactive(cfg, "dev-1", "gimp.desktop", 8_500_000, None).unwrap());
        assert!(record_video_inactive(cfg, "dev-2", "firefox.desktop", 8_500_000, None).unwrap());

        // Clear single app; device remains because gimp.desktop is still present.
        let after_clear_app = clear_app_diagnostic(cfg, "dev-1", "firefox.desktop").unwrap();
        assert!(after_clear_app.get("dev-1", "firefox.desktop").is_none());
        assert!(after_clear_app.get("dev-1", "gimp.desktop").is_some());

        // Clear last app on dev-1; dev-1 map is pruned.
        let after_clear_last = clear_app_diagnostic(cfg, "dev-1", "gimp.desktop").unwrap();
        assert!(!after_clear_last.devices.contains_key("dev-1"));
        assert!(after_clear_last.get("dev-2", "firefox.desktop").is_some());

        // Clear whole device.
        let after_clear_dev = clear_device_diagnostics(cfg, "dev-2").unwrap();
        assert!(after_clear_dev.devices.is_empty());
    }

    #[test]
    fn test_concurrent_diagnostics_writes_preserve_all_entries() {
        let dir = TempDirGuard::new("qwp-diag-concurrent");
        let cfg = dir.path().to_path_buf();
        let threads = 8usize;
        let apps_per_thread = 10usize;

        std::thread::scope(|s| {
            for t in 0..threads {
                let cfg_ref = &cfg;
                s.spawn(move || {
                    for a in 0..apps_per_thread {
                        let dev_id = format!("dev-{t}");
                        let app_id = format!("app-{a}.desktop");
                        if a % 2 == 0 {
                            record_video_inactive(
                                cfg_ref,
                                &dev_id,
                                &app_id,
                                9_000_000 + a as u64,
                                Some("h264,hw".to_string()),
                            )
                            .unwrap();
                        } else {
                            record_video_error(
                                cfg_ref,
                                &dev_id,
                                &app_id,
                                VideoErrorSide::Server,
                                VideoErrorKind::RuntimeFailed,
                                format!("err-{t}-{a}"),
                                Some("av1,sw".to_string()),
                            )
                            .unwrap();
                        }
                    }
                });
            }
        });

        let loaded = AppDiagnosticsFile::load_or_default(&cfg);
        assert_eq!(loaded.devices.len(), threads);
        for t in 0..threads {
            let dev_id = format!("dev-{t}");
            for a in 0..apps_per_thread {
                let app_id = format!("app-{a}.desktop");
                assert!(
                    loaded.get(&dev_id, &app_id).is_some(),
                    "missing diagnostic entry for ({dev_id}, {app_id})"
                );
            }
        }
    }

    #[test]
    fn test_concurrent_record_dismiss_and_clear_stays_valid() {
        let dir = TempDirGuard::new("qwp-diag-mixed");
        let cfg = dir.path().to_path_buf();

        std::thread::scope(|s| {
            for t in 0..6 {
                let cfg_ref = &cfg;
                s.spawn(move || {
                    for i in 0..15 {
                        let app_id = format!("app-{}.desktop", i % 4);
                        match (t + i) % 3 {
                            0 => {
                                record_video_inactive(cfg_ref, "dev-mix", &app_id, 9_500_000, None)
                                    .unwrap();
                            }
                            1 => {
                                dismiss_app_diagnostic(cfg_ref, "dev-mix", &app_id).unwrap();
                            }
                            _ => {
                                clear_app_diagnostic(cfg_ref, "dev-mix", &app_id).unwrap();
                            }
                        }
                    }
                });
            }
        });

        let raw = fs::read_to_string(AppDiagnosticsFile::path(&cfg)).unwrap();
        let parsed: AppDiagnosticsFile = serde_json::from_str(&raw).unwrap();
        assert!(parsed.devices.len() <= 1);
    }

    #[test]
    fn test_diagnostics_lock_blocks_and_merges_external_update() {
        let dir = TempDirGuard::new("qwp-diag-lock-block");
        let cfg = dir.path().to_path_buf();

        let held_lock = open_diagnostics_lock_file(&cfg).unwrap();
        held_lock.lock().unwrap();

        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let cfg_worker = cfg.clone();
        let worker = std::thread::spawn(move || {
            let res = record_video_inactive(
                &cfg_worker,
                "dev-1",
                "app-b.desktop",
                10_000_000,
                Some("h264,hw".to_string()),
            );
            let _ = done_tx.send(res);
        });

        assert!(
            done_rx
                .recv_timeout(std::time::Duration::from_millis(50))
                .is_err(),
            "worker should block while diagnostics lock is held"
        );

        let mut external = AppDiagnosticsFile::default();
        external.devices.entry("dev-1".to_string()).or_default().insert(
            "app-a.desktop".to_string(),
            AppVideoDiagnostic {
                detected_at_unix: 1,
                issue: VideoDiagnosticKind::VideoInactive {
                    buffer_bytes: 8_000_000,
                },
                video_spec: None,
                dismissed: false,
                last_notified_at_unix: Some(1),
            },
        );
        external.save_unlocked(&cfg).unwrap();

        drop(held_lock);

        done_rx
            .recv_timeout(std::time::Duration::from_secs(3))
            .expect("worker should finish after lock release")
            .unwrap();
        worker.join().unwrap();

        let final_store = AppDiagnosticsFile::load_or_default(&cfg);
        assert!(final_store.get("dev-1", "app-a.desktop").is_some());
        assert!(final_store.get("dev-1", "app-b.desktop").is_some());
    }
}
