use std::collections::VecDeque;

use serde::Serialize;

use crate::cli::{BufferMode, LoadPattern, PacingMode};

pub const GRAPH_BUCKET_MS: u64 = 100;
pub const GRAPH_HISTORY_LEN: usize = 100; // 100 * 100ms = 10s
const FPS_WINDOW_BUCKETS: usize = 5; // 500ms smoothing window

/// Per-frame timing sample produced by the render loop.
#[derive(Debug, Clone, Copy)]
pub struct FrameSample {
    pub draw_ms: f64,
    pub upload_ms: f64,
    pub commit_ms: f64,
    pub wait_rel_ms: f64,
    pub frame_cb_ms: Option<f64>,
}

/// Serializable periodic or final benchmark report (`--json-stats`).
#[derive(Debug, Clone, Serialize)]
pub struct StatsReport {
    pub kind: &'static str,
    pub elapsed_ms: u64,
    pub frames: u64,
    pub window_frames: u64,
    pub app_fps: f64,
    pub mode: &'static str,
    pub pattern: &'static str,
    pub width: u32,
    pub height: u32,
    pub pacing: &'static str,
    pub modifier: String,
    pub draw_avg_ms: f64,
    pub draw_max_ms: f64,
    pub upload_avg_ms: f64,
    pub upload_max_ms: f64,
    pub commit_avg_ms: f64,
    pub wait_rel_avg_ms: f64,
    pub wait_rel_max_ms: f64,
    pub frame_cb_avg_ms: Option<f64>,
    pub stalls: u64,
    pub echo_count: u64,
}

impl StatsReport {
    pub fn format_human(&self) -> String {
        let fcb = self
            .frame_cb_avg_ms
            .map_or_else(|| "--".to_string(), |v| format!("{v:.1}ms"));
        format!(
            "[{}] t={}ms frames={} fps={:.1} mode={} pat={} {}x{} mod={} draw={:.2}/{:.2}ms upl={:.2}/{:.2}ms cmt={:.2}ms wait={:.2}/{:.2}ms fcb={} stalls={} echo={}",
            self.kind,
            self.elapsed_ms,
            self.frames,
            self.app_fps,
            self.mode,
            self.pattern,
            self.width,
            self.height,
            self.modifier,
            self.draw_avg_ms,
            self.draw_max_ms,
            self.upload_avg_ms,
            self.upload_max_ms,
            self.commit_avg_ms,
            self.wait_rel_avg_ms,
            self.wait_rel_max_ms,
            fcb,
            self.stalls,
            self.echo_count,
        )
    }
}

#[derive(Debug, Default, Clone)]
struct Bucket {
    frames: u64,
    draw_sum: f64,
    draw_max: f64,
    upload_sum: f64,
    upload_max: f64,
    commit_sum: f64,
    wait_rel_sum: f64,
    wait_rel_max: f64,
    frame_cb_sum: f64,
    frame_cb_count: u64,
    stalls: u64,
}

impl Bucket {
    fn record(&mut self, sample: FrameSample) {
        self.frames += 1;
        self.draw_sum += sample.draw_ms;
        self.draw_max = self.draw_max.max(sample.draw_ms);
        self.upload_sum += sample.upload_ms;
        self.upload_max = self.upload_max.max(sample.upload_ms);
        self.commit_sum += sample.commit_ms;
        self.wait_rel_sum += sample.wait_rel_ms;
        self.wait_rel_max = self.wait_rel_max.max(sample.wait_rel_ms);
        if let Some(fcb) = sample.frame_cb_ms {
            self.frame_cb_sum += fcb;
            self.frame_cb_count += 1;
        }
    }

    fn avg(sum: f64, count: u64) -> f64 {
        if count == 0 {
            0.0
        } else {
            sum / (count as f64)
        }
    }
}

/// Accumulates per-interval and session-total metrics.
#[derive(Debug, Default)]
pub struct RollingStats {
    window: Bucket,
    total: Bucket,
    last_app_fps: f64,
}

impl RollingStats {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_frame(&mut self, sample: FrameSample) {
        self.window.record(sample);
        self.total.record(sample);
    }

    pub fn record_stall(&mut self) {
        self.window.stalls += 1;
        self.total.stalls += 1;
    }

    pub fn reset(&mut self) {
        self.window = Bucket::default();
        self.total = Bucket::default();
        self.last_app_fps = 0.0;
    }

    pub fn current_app_fps(&self) -> f64 {
        self.last_app_fps
    }

    pub fn total_stalls(&self) -> u64 {
        self.total.stalls
    }

    /// Flush the current periodic window and return a `StatsReport`.
    #[allow(clippy::too_many_arguments)]
    pub fn flush_window(
        &mut self,
        window_secs: f64,
        elapsed_ms: u64,
        mode: BufferMode,
        pattern: LoadPattern,
        width: u32,
        height: u32,
        pacing: PacingMode,
        modifier: String,
        echo_count: u64,
    ) -> StatsReport {
        let w = std::mem::take(&mut self.window);
        let fps = if window_secs > 0.0 {
            (w.frames as f64) / window_secs
        } else {
            0.0
        };
        self.last_app_fps = fps;
        Self::build_report(
            "interval",
            elapsed_ms,
            self.total.frames,
            w.frames,
            fps,
            mode,
            pattern,
            width,
            height,
            pacing,
            modifier,
            &w,
            echo_count,
        )
    }

    /// Produce the session-wide summary report.
    #[allow(clippy::too_many_arguments)]
    pub fn summary(
        &self,
        elapsed_ms: u64,
        mode: BufferMode,
        pattern: LoadPattern,
        width: u32,
        height: u32,
        pacing: PacingMode,
        modifier: String,
        echo_count: u64,
    ) -> StatsReport {
        let secs = (elapsed_ms as f64) / 1000.0;
        let fps = if secs > 0.0 {
            (self.total.frames as f64) / secs
        } else {
            0.0
        };
        Self::build_report(
            "summary",
            elapsed_ms,
            self.total.frames,
            self.total.frames,
            fps,
            mode,
            pattern,
            width,
            height,
            pacing,
            modifier,
            &self.total,
            echo_count,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn build_report(
        kind: &'static str,
        elapsed_ms: u64,
        total_frames: u64,
        window_frames: u64,
        app_fps: f64,
        mode: BufferMode,
        pattern: LoadPattern,
        width: u32,
        height: u32,
        pacing: PacingMode,
        modifier: String,
        b: &Bucket,
        echo_count: u64,
    ) -> StatsReport {
        StatsReport {
            kind,
            elapsed_ms,
            frames: total_frames,
            window_frames,
            app_fps,
            mode: mode.cli_name(),
            pattern: pattern.cli_name(),
            width,
            height,
            pacing: pacing.label(),
            modifier,
            draw_avg_ms: Bucket::avg(b.draw_sum, b.frames),
            draw_max_ms: b.draw_max,
            upload_avg_ms: Bucket::avg(b.upload_sum, b.frames),
            upload_max_ms: b.upload_max,
            commit_avg_ms: Bucket::avg(b.commit_sum, b.frames),
            wait_rel_avg_ms: Bucket::avg(b.wait_rel_sum, b.frames),
            wait_rel_max_ms: b.wait_rel_max,
            frame_cb_avg_ms: if b.frame_cb_count > 0 {
                Some(Bucket::avg(b.frame_cb_sum, b.frame_cb_count))
            } else {
                None
            },
            stalls: b.stalls,
            echo_count,
        }
    }
}

/// One 100ms sample point for the rolling 10-second HUD graph (`FPS`, `FCB`, `WAIT`, `TOT`).
#[derive(Debug, Clone, Copy, Default)]
pub struct GraphPoint {
    pub fps: f64,
    pub fcb_ms: Option<f64>,
    pub wait_ms: f64,
    pub tot_ms: f64,
}

#[derive(Debug, Default)]
struct GraphBucketAccum {
    frames: u64,
    tot_sum: f64,
    wait_max: f64,
    fcb_sum: f64,
    fcb_count: u64,
}

/// Accumulates 100ms time-series buckets covering the most recent 10 seconds.
#[derive(Debug, Default)]
pub struct GraphHistory {
    points: VecDeque<GraphPoint>,
    recent_fps_windows: VecDeque<(u64, f64)>,
    current: GraphBucketAccum,
    last_fcb_ms: Option<f64>,
}

impl GraphHistory {
    pub fn new() -> Self {
        Self {
            points: VecDeque::with_capacity(GRAPH_HISTORY_LEN),
            recent_fps_windows: VecDeque::with_capacity(FPS_WINDOW_BUCKETS),
            current: GraphBucketAccum::default(),
            last_fcb_ms: None,
        }
    }

    pub fn record_frame(&mut self, sample: FrameSample) {
        self.current.frames += 1;
        self.current.tot_sum += sample.draw_ms + sample.upload_ms + sample.commit_ms;
        self.current.wait_max = self.current.wait_max.max(sample.wait_rel_ms);
        if let Some(fcb) = sample.frame_cb_ms {
            self.current.fcb_sum += fcb;
            self.current.fcb_count += 1;
        }
    }

    pub fn flush_bucket(&mut self, bucket_secs: f64, active_wait_ms: f64) {
        let acc = std::mem::take(&mut self.current);
        let dt = bucket_secs.max(1e-4);

        if self.recent_fps_windows.len() == FPS_WINDOW_BUCKETS {
            self.recent_fps_windows.pop_front();
        }
        self.recent_fps_windows.push_back((acc.frames, dt));

        let (sum_frames, sum_secs) = self
            .recent_fps_windows
            .iter()
            .fold((0u64, 0.0f64), |(f, s), &(bf, bs)| (f + bf, s + bs));
        let fps = if sum_secs > 0.0 {
            (sum_frames as f64) / sum_secs
        } else {
            0.0
        };

        let fcb_ms = if acc.fcb_count > 0 {
            let avg = acc.fcb_sum / (acc.fcb_count as f64);
            self.last_fcb_ms = Some(avg);
            Some(avg)
        } else {
            self.last_fcb_ms
        };

        let wait_ms = acc.wait_max.max(active_wait_ms);
        let tot_ms = if acc.frames > 0 {
            acc.tot_sum / (acc.frames as f64)
        } else {
            0.0
        };

        if self.points.len() == GRAPH_HISTORY_LEN {
            self.points.pop_front();
        }
        self.points.push_back(GraphPoint {
            fps,
            fcb_ms,
            wait_ms,
            tot_ms,
        });
    }

    pub fn copy_points_into(&self, dst: &mut Vec<GraphPoint>) {
        dst.clear();
        dst.extend(self.points.iter().copied());
    }

    pub fn reset(&mut self) {
        self.points.clear();
        self.recent_fps_windows.clear();
        self.current = GraphBucketAccum::default();
        self.last_fcb_ms = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rolling_stats_aggregates_window_and_summary_json() {
        let mut stats = RollingStats::new();
        stats.record_frame(FrameSample {
            draw_ms: 1.5,
            upload_ms: 0.5,
            commit_ms: 0.2,
            wait_rel_ms: 0.0,
            frame_cb_ms: Some(16.0),
        });
        stats.record_frame(FrameSample {
            draw_ms: 2.5,
            upload_ms: 1.5,
            commit_ms: 0.4,
            wait_rel_ms: 2.0,
            frame_cb_ms: Some(18.0),
        });
        stats.record_stall();

        let interval = stats.flush_window(
            1.0,
            1000,
            BufferMode::DmabufXr24,
            LoadPattern::Plasma,
            1280,
            720,
            PacingMode::Fixed,
            "0x0".to_string(),
            3,
        );
        assert_eq!(interval.window_frames, 2);
        assert!((interval.draw_avg_ms - 2.0).abs() < 1e-6);
        assert!((interval.draw_max_ms - 2.5).abs() < 1e-6);
        assert!((interval.frame_cb_avg_ms.unwrap() - 17.0).abs() < 1e-6);
        assert_eq!(interval.stalls, 1);

        let json = serde_json::to_string(&interval).expect("serialize stats");
        assert!(json.contains("\"mode\":\"dmabuf-xr24\""));
        assert!(json.contains("\"stalls\":1"));

        let summary = stats.summary(
            2000,
            BufferMode::DmabufXr24,
            LoadPattern::Plasma,
            1280,
            720,
            PacingMode::Fixed,
            "0x0".to_string(),
            3,
        );
        assert_eq!(summary.frames, 2);
        assert!((summary.app_fps - 1.0).abs() < 1e-6);
    }

    #[test]
    fn graph_history_caps_at_100_buckets_and_captures_stalls() {
        let mut gh = GraphHistory::new();
        for idx in 0..120u32 {
            for _ in 0..6 {
                gh.record_frame(FrameSample {
                    draw_ms: 2.0,
                    upload_ms: 0.5,
                    commit_ms: 0.5,
                    wait_rel_ms: if idx == 119 { 12.0 } else { 0.0 },
                    frame_cb_ms: if idx % 2 == 0 { Some(16.0) } else { None },
                });
            }
            gh.flush_bucket(0.1, if idx == 119 { 25.0 } else { 0.0 });
        }

        let mut pts = Vec::new();
        gh.copy_points_into(&mut pts);
        assert_eq!(pts.len(), GRAPH_HISTORY_LEN);
        let last = pts.last().unwrap();
        assert!((last.fps - 60.0).abs() < 1e-6);
        assert!((last.tot_ms - 3.0).abs() < 1e-6);
        assert!((last.wait_ms - 25.0).abs() < 1e-6);
        assert_eq!(last.fcb_ms, Some(16.0));

        gh.reset();
        gh.copy_points_into(&mut pts);
        assert!(pts.is_empty());
    }
}
