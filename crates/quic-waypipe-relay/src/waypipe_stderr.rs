use std::collections::{HashSet, VecDeque};

use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::ChildStderr;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use quic_waypipe_core::control::{RemoteLogLevel, VideoErrorKind};

const MAX_DETAIL_CHARS: usize = 300;
const MAX_REMOTE_LOGS_PER_SESSION: usize = 64;
const MAX_TAIL_STDERR_LINES: usize = 8;

fn truncate_detail(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}...")
    } else {
        prefix
    }
}

/// Classify a single `waypipe` stderr line into a `VideoErrorKind` and truncated detail string.
pub fn classify_waypipe_stderr_line(line: &str) -> Option<(VideoErrorKind, String)> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }

    let kind = if trimmed.contains("Stream image size") && trimmed.contains("is too small") {
        VideoErrorKind::ImageSizeTooSmall
    } else if trimmed.contains("Video format ") && trimmed.contains("is not supported") {
        VideoErrorKind::FormatNotSupported
    } else if trimmed.contains("Video base extensions: missing")
        || trimmed.contains("Video enc extensions: missing")
        || trimmed.contains("Video dec extensions: missing")
    {
        VideoErrorKind::HwUnsupported
    } else if trimmed.contains("Failed to open codec context")
        || trimmed.contains("Failed to initialize vulkan hwdevice")
        || trimmed.contains("Failed to initialize hwframe context")
        || trimmed.contains("Failed to initialize hw frames")
        || trimmed.contains("Failed to load libavcodec")
        || trimmed.contains("Video encoding/decoding is disabled")
    {
        VideoErrorKind::CodecInitFailed
    } else if trimmed.contains("Failed to send video packet")
        || trimmed.contains("Failed to receive video packet")
        || trimmed.contains("Failed to receive video frame")
        || (trimmed.contains("internal error:") && trimmed.contains("src/video.rs:"))
    {
        VideoErrorKind::RuntimeFailed
    } else {
        return None;
    };

    Some((kind, truncate_detail(trimmed, MAX_DETAIL_CHARS)))
}

/// Classify important remote error/warning stderr lines (excluding `VideoErrorKind` lines,
/// which are delivered via `ControlMsg::VideoErrorDetected`) for live GUI display.
pub fn classify_remote_stderr_log(line: &str) -> Option<(RemoteLogLevel, &'static str, String)> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }

    if let Some((_, msg)) = trimmed.split_once("QWP_BENCH_ERROR:") {
        let detail = msg.trim();
        if !detail.is_empty() {
            return Some((
                RemoteLogLevel::Error,
                "bench",
                truncate_detail(detail, MAX_DETAIL_CHARS),
            ));
        }
        return None;
    }
    if let Some((_, msg)) = trimmed.split_once("QWP_BENCH_WARN:") {
        let detail = msg.trim();
        if !detail.is_empty() {
            return Some((
                RemoteLogLevel::Warn,
                "bench",
                truncate_detail(detail, MAX_DETAIL_CHARS),
            ));
        }
        return None;
    }

    if classify_waypipe_stderr_line(trimmed).is_some() {
        return None;
    }

    // Ignore normal waypipe debug lines or benign exit notice.
    if trimmed.contains(" dbg ")
        || trimmed.contains(" dbg]")
        || trimmed.starts_with("Exiting, main command has stopped")
    {
        return None;
    }

    let lower = trimmed.to_ascii_lowercase();
    let is_waypipe_error = trimmed.contains("Invalid ")
        || trimmed.contains("Unknown ")
        || trimmed.contains("No such file or directory")
        || trimmed.contains("Permission denied")
        || trimmed.contains("Failed to spawn")
        || trimmed.contains("Failed to exec")
        || trimmed.contains("Failed to open")
        || trimmed.contains("Cannot ")
        || lower.contains("no such file or directory")
        || lower.contains("permission denied")
        || lower.contains("failed to ")
        || lower.contains("could not ")
        || lower.contains("unable to ")
        || (lower.contains("xwayland")
            && (lower.contains("error")
                || lower.contains("failed")
                || lower.contains("cannot")
                || lower.contains("missing")))
        || lower.contains("internal error:")
        || lower.starts_with("error:")
        || lower.contains(" error:");

    if is_waypipe_error {
        return Some((
            RemoteLogLevel::Error,
            "waypipe",
            truncate_detail(trimmed, MAX_DETAIL_CHARS),
        ));
    }

    None
}

/// Read `waypipe` stderr line-by-line, forward every line verbatim to local `stderr`,
/// and send deduplicated `VideoErrorKind` detections onto `tx`.
pub fn spawn_waypipe_stderr_monitor(
    stderr: ChildStderr,
    tx: mpsc::Sender<(VideoErrorKind, String)>,
) -> JoinHandle<()> {
    let handle = spawn_waypipe_stderr_monitor_with_logs(stderr, tx, None);
    tokio::spawn(async move {
        let _ = handle.await;
    })
}

/// Read `waypipe` stderr line-by-line, forward every line verbatim to local `stderr`,
/// send deduplicated `VideoErrorKind` detections onto `video_tx`, and optionally forward
/// important remote logs onto `log_tx`. Returns up to the last `MAX_TAIL_STDERR_LINES`
/// non-debug stderr lines when the stream closes.
pub fn spawn_waypipe_stderr_monitor_with_logs(
    stderr: ChildStderr,
    video_tx: mpsc::Sender<(VideoErrorKind, String)>,
    log_tx: Option<mpsc::Sender<(RemoteLogLevel, String, String)>>,
) -> JoinHandle<Vec<String>> {
    tokio::spawn(async move {
        let mut reader = BufReader::new(stderr);
        let mut buf = Vec::with_capacity(512);
        let mut seen_kinds = HashSet::new();
        let mut seen_logs = HashSet::new();
        let mut tail_lines: VecDeque<String> = VecDeque::with_capacity(MAX_TAIL_STDERR_LINES);

        loop {
            buf.clear();
            match reader.read_until(b'\n', &mut buf).await {
                Ok(0) => break,
                Ok(_) => {
                    let raw = String::from_utf8_lossy(&buf);
                    let line = raw.trim_end_matches(&['\r', '\n'][..]);
                    eprintln!("{line}");
                    let trimmed = line.trim();
                    if !trimmed.is_empty()
                        && !trimmed.contains(" dbg ")
                        && !trimmed.contains(" dbg]")
                        && !trimmed.starts_with("Exiting, main command has stopped")
                    {
                        if tail_lines.len() == MAX_TAIL_STDERR_LINES {
                            tail_lines.pop_front();
                        }
                        tail_lines.push_back(truncate_detail(trimmed, MAX_DETAIL_CHARS));
                    }
                    if let Some((kind, detail)) = classify_waypipe_stderr_line(line) {
                        if seen_kinds.insert(kind) {
                            let _ = video_tx.send((kind, detail)).await;
                        }
                    } else if let Some(ref ltx) = log_tx {
                        if seen_logs.len() < MAX_REMOTE_LOGS_PER_SESSION {
                            if let Some((level, source, detail)) = classify_remote_stderr_log(line) {
                                let key = (level, source, detail.clone());
                                if seen_logs.insert(key) {
                                    let _ = ltx
                                        .try_send((level, source.to_string(), detail));
                                }
                            }
                        }
                    }
                }
                Err(_) => break,
            }
        }

        tail_lines.into_iter().collect()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_classify_waypipe_stderr_line_patterns() {
        assert_eq!(
            classify_waypipe_stderr_line(
                "waypipe-server internal error: src/video.rs:1449: Stream image size 64x64 is too small (< 128x128)"
            )
            .map(|(k, _)| k),
            Some(VideoErrorKind::ImageSizeTooSmall)
        );
        assert_eq!(
            classify_waypipe_stderr_line(
                "waypipe-server internal error: src/video.rs:1858: Stream image size 48x48 is too small (< 64x64 input size for yuv conversion)"
            )
            .map(|(k, _)| k),
            Some(VideoErrorKind::ImageSizeTooSmall)
        );
        assert_eq!(
            classify_waypipe_stderr_line(
                "waypipe-client internal error: src/mainloop.rs:1740: Video format H264 at 1280x720 is not supported"
            )
            .map(|(k, _)| k),
            Some(VideoErrorKind::FormatNotSupported)
        );
        assert_eq!(
            classify_waypipe_stderr_line(
                "[12.34 dbg] Video enc extensions: missing VK_KHR_video_encode_h264"
            )
            .map(|(k, _)| k),
            Some(VideoErrorKind::HwUnsupported)
        );
        assert_eq!(
            classify_waypipe_stderr_line(
                "waypipe-server internal error: src/video.rs:362: Failed to open codec context for h264_vulkan: Invalid argument"
            )
            .map(|(k, _)| k),
            Some(VideoErrorKind::CodecInitFailed)
        );
        assert_eq!(
            classify_waypipe_stderr_line(
                "waypipe-server internal error: src/video.rs:343: Failed to initialize vulkan hwdevice: Generic error"
            )
            .map(|(k, _)| k),
            Some(VideoErrorKind::CodecInitFailed)
        );
        assert_eq!(
            classify_waypipe_stderr_line(
                "Failed to load libavcodec (+ libavutil, etc.): libavcodec.so: cannot open shared object file. Video encoding/decoding is disabled."
            )
            .map(|(k, _)| k),
            Some(VideoErrorKind::CodecInitFailed)
        );
        assert_eq!(
            classify_waypipe_stderr_line(
                "waypipe-server internal error: src/video.rs:381: Failed to send video packet to h264_vulkan: error"
            )
            .map(|(k, _)| k),
            Some(VideoErrorKind::RuntimeFailed)
        );
        assert_eq!(
            classify_waypipe_stderr_line(
                "waypipe-server internal error: src/video.rs:1019: Failed to create plane Vulkan image: OUT_OF_DEVICE_MEMORY"
            )
            .map(|(k, _)| k),
            Some(VideoErrorKind::RuntimeFailed)
        );

        // Normal log lines do not trigger video error notifications.
        assert_eq!(classify_waypipe_stderr_line(""), None);
        assert_eq!(
            classify_waypipe_stderr_line("[46.12 dbg waypipe-client] Starting client main process"),
            None
        );
        assert_eq!(
            classify_waypipe_stderr_line("Exiting, main command has stopped"),
            None
        );
    }

    #[test]
    fn test_classify_remote_stderr_log_extracts_only_important_lines() {
        assert_eq!(
            classify_remote_stderr_log(
                "QWP_BENCH_ERROR: DMABUF (DMABUF XR24) requested, but zwp_linux_dmabuf_v1 is unavailable"
            ),
            Some((
                RemoteLogLevel::Error,
                "bench",
                "DMABUF (DMABUF XR24) requested, but zwp_linux_dmabuf_v1 is unavailable"
                    .to_string()
            ))
        );
        assert_eq!(
            classify_remote_stderr_log(
                "2026-12-06 WARN bench: QWP_BENCH_WARN: persistent buffer release stall (3100ms)"
            ),
            Some((
                RemoteLogLevel::Warn,
                "bench",
                "persistent buffer release stall (3100ms)".to_string()
            ))
        );
        assert_eq!(
            classify_remote_stderr_log("Invalid compression method 'bogus'"),
            Some((
                RemoteLogLevel::Error,
                "waypipe",
                "Invalid compression method 'bogus'".to_string()
            ))
        );
        assert_eq!(
            classify_remote_stderr_log("Failed to spawn child process: No such file or directory"),
            Some((
                RemoteLogLevel::Error,
                "waypipe",
                "Failed to spawn child process: No such file or directory".to_string()
            ))
        );
        assert_eq!(
            classify_remote_stderr_log("waypipe: failed to connect to compositor"),
            Some((
                RemoteLogLevel::Error,
                "waypipe",
                "waypipe: failed to connect to compositor".to_string()
            ))
        );
        assert_eq!(
            classify_remote_stderr_log("could not start xwayland-satellite: missing binary"),
            Some((
                RemoteLogLevel::Error,
                "waypipe",
                "could not start xwayland-satellite: missing binary".to_string()
            ))
        );

        // Video errors go through VideoErrorDetected, not RemoteLog.
        assert_eq!(
            classify_remote_stderr_log(
                "waypipe-server internal error: src/video.rs:362: Failed to open codec context for h264_vulkan: Invalid argument"
            ),
            None
        );
        // Normal logs and bench stats must be ignored.
        assert_eq!(classify_remote_stderr_log(""), None);
        assert_eq!(
            classify_remote_stderr_log("[46.12 dbg waypipe-server] Starting server main process"),
            None
        );
        assert_eq!(
            classify_remote_stderr_log("Exiting, main command has stopped"),
            None
        );
        assert_eq!(
            classify_remote_stderr_log("2026-12-06 INFO opened GBM device for DMABUF allocation"),
            None
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_stderr_monitor_collects_tail_lines_excluding_dbg_and_normal_exit() {
        let mut child = tokio::process::Command::new("sh")
            .args([
                "-c",
                "printf '[1.0 dbg waypipe] debug line\\nline A\\nline B\\nExiting, main command has stopped\\n' >&2",
            ])
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let stderr = child.stderr.take().unwrap();
        let (vtx, _vrx) = mpsc::channel(4);
        let (ltx, _lrx) = mpsc::channel(4);
        let handle = spawn_waypipe_stderr_monitor_with_logs(stderr, vtx, Some(ltx));
        let _ = child.wait().await.unwrap();
        let tail = handle.await.unwrap();
        assert_eq!(tail, vec!["line A".to_string(), "line B".to_string()]);
    }
}
