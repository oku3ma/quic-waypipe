use std::path::PathBuf;

use clap::{Parser, ValueEnum};
use serde::Serialize;

/// Rendering buffer path and pixel format mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum BufferMode {
    /// Mode A: DMABUF with opaque DRM_FORMAT_XRGB8888 (XR24) + opaque_region.
    #[value(name = "dmabuf-xr24")]
    DmabufXr24,
    /// Mode B: DMABUF with alpha-capable DRM_FORMAT_ARGB8888 (AR24) + no opaque_region.
    #[value(name = "dmabuf-ar24")]
    DmabufAr24,
    /// Mode C: CPU shared memory via wl_shm (bypasses GPU / DMABUF).
    #[value(name = "shm")]
    Shm,
}

impl BufferMode {
    /// Returns the DRM FourCC code for DMABUF modes, or `None` for `wl_shm`.
    pub fn drm_fourcc(self) -> Option<u32> {
        match self {
            Self::DmabufXr24 => Some(crate::gbm::DRM_FORMAT_XRGB8888),
            Self::DmabufAr24 => Some(crate::gbm::DRM_FORMAT_ARGB8888),
            Self::Shm => None,
        }
    }

    /// Returns whether this mode uses DMABUF.
    pub fn is_dmabuf(self) -> bool {
        !matches!(self, Self::Shm)
    }

    /// Returns a concise display label for the HUD and logs.
    pub fn label(self) -> &'static str {
        match self {
            Self::DmabufXr24 => "DMABUF XR24",
            Self::DmabufAr24 => "DMABUF AR24",
            Self::Shm => "WL_SHM",
        }
    }

    /// Returns a prominent status-line description for the HUD.
    pub fn detail_label(self) -> &'static str {
        match self {
            Self::DmabufXr24 => "MODE A: DMABUF XR24 (OPAQUE)",
            Self::DmabufAr24 => "MODE B: DMABUF AR24 (ALPHA)",
            Self::Shm => "MODE C: WL_SHM (CPU)",
        }
    }

    /// Returns the CLI identifier string.
    pub fn cli_name(self) -> &'static str {
        match self {
            Self::DmabufXr24 => "dmabuf-xr24",
            Self::DmabufAr24 => "dmabuf-ar24",
            Self::Shm => "shm",
        }
    }
}

/// Workload animation pattern.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum LoadPattern {
    /// Pattern 1: Full-screen continuous smooth plasma / hue gradient.
    Plasma,
    /// Pattern 2: High-entropy animated noise + moving fine checkerboard.
    Entropy,
    /// Pattern 3: Static background with ~15% scrolling strip + exact damage_buffer.
    Partial,
}

impl LoadPattern {
    pub fn label(self) -> &'static str {
        match self {
            Self::Plasma => "PLASMA",
            Self::Entropy => "ENTROPY",
            Self::Partial => "PARTIAL 15%",
        }
    }

    pub fn cli_name(self) -> &'static str {
        match self {
            Self::Plasma => "plasma",
            Self::Entropy => "entropy",
            Self::Partial => "partial",
        }
    }
}

/// Standard resolution presets for step-by-step bottleneck hunting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize)]
pub enum ResolutionPreset {
    #[value(name = "800x600")]
    Svga800x600,
    #[value(name = "1280x720")]
    Hd1280x720,
    #[value(name = "1920x1080")]
    Fhd1920x1080,
}

impl ResolutionPreset {
    pub fn dimensions(self) -> (u32, u32) {
        match self {
            Self::Svga800x600 => (800, 600),
            Self::Hd1280x720 => (1280, 720),
            Self::Fhd1920x1080 => (1920, 1080),
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Svga800x600 => Self::Hd1280x720,
            Self::Hd1280x720 => Self::Fhd1920x1080,
            Self::Fhd1920x1080 => Self::Svga800x600,
        }
    }

    pub fn from_dimensions(w: u32, h: u32) -> Option<Self> {
        match (w, h) {
            (800, 600) => Some(Self::Svga800x600),
            (1280, 720) => Some(Self::Hd1280x720),
            (1920, 1080) => Some(Self::Fhd1920x1080),
            _ => None,
        }
    }
}

/// Frame commit pacing strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum PacingMode {
    /// Fixed timer pacing at `--fps` (exposes transport queue saturation independent of RTT lockstep).
    Fixed,
    /// Pace commits strictly on `wl_surface.frame` callbacks (reproduces RTT lockstep).
    FrameCallback,
}

impl PacingMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Fixed => "FIXED",
            Self::FrameCallback => "FRAME_CB",
        }
    }

    pub fn toggle(self) -> Self {
        match self {
            Self::Fixed => Self::FrameCallback,
            Self::FrameCallback => Self::Fixed,
        }
    }
}

/// Dedicated Wayland benchmark & diagnostic GUI for `quic-waypipe`.
#[derive(Debug, Clone, Parser)]
#[command(
    name = "quic-waypipe-bench",
    version,
    about = "Native Wayland benchmark & diagnostic GUI for isolating quic-waypipe DMABUF/SHM and transport bottlenecks"
)]
pub struct BenchCli {
    /// Tracing log level filter (e.g., error, warn, info, debug)
    #[arg(long, default_value = "info")]
    pub log_level: String,

    /// Initial buffer mode: dmabuf-xr24 (Mode A), dmabuf-ar24 (Mode B), or shm (Mode C)
    #[arg(long, value_enum, default_value_t = BufferMode::DmabufXr24)]
    pub mode: BufferMode,

    /// Fail immediately instead of falling back to wl_shm when DMABUF initialization fails
    #[arg(long)]
    pub strict_mode: bool,

    /// Initial workload pattern
    #[arg(long, value_enum, default_value_t = LoadPattern::Plasma)]
    pub pattern: LoadPattern,

    /// Initial window resolution preset
    #[arg(long, value_enum, default_value_t = ResolutionPreset::Hd1280x720)]
    pub resolution: ResolutionPreset,

    /// Override initial window width in pixels (320..=7680)
    #[arg(long, value_parser = clap::value_parser!(u32).range(320..=7680))]
    pub width: Option<u32>,

    /// Override initial window height in pixels (240..=4320)
    #[arg(long, value_parser = clap::value_parser!(u32).range(240..=4320))]
    pub height: Option<u32>,

    /// Target frame rate for fixed pacing mode (1..=240)
    #[arg(long, default_value_t = 60, value_parser = clap::value_parser!(u32).range(1..=240))]
    pub fps: u32,

    /// Frame pacing mode: fixed timer or wl_surface.frame callback
    #[arg(long, value_enum, default_value_t = PacingMode::Fixed)]
    pub pacing: PacingMode,

    /// Explicit DRM render node path (e.g. /dev/dri/renderD128); auto-detected from dmabuf feedback if omitted
    #[arg(long)]
    pub drm_node: Option<PathBuf>,

    /// Run for a fixed duration in seconds and exit with a summary report
    #[arg(long)]
    pub duration: Option<u64>,

    /// Periodic statistics output interval in seconds (0 disables periodic logs)
    #[arg(long, default_value_t = 1)]
    pub stats_interval: u64,

    /// Emit periodic and final statistics as JSONL on stdout
    #[arg(long)]
    pub json_stats: bool,

    /// Hide the top clickable control bar in the HUD
    #[arg(long)]
    pub no_hud_controls: bool,

    /// Hide the 10-second rolling metrics graph panel in the HUD
    #[arg(long)]
    pub no_graph: bool,
}

impl BenchCli {
    /// Resolve initial `(width, height)` applying `--width` / `--height` overrides over `--resolution`.
    pub fn initial_dimensions(&self) -> (u32, u32) {
        let (preset_w, preset_h) = self.resolution.dimensions();
        (
            self.width.unwrap_or(preset_w),
            self.height.unwrap_or(preset_h),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_defaults_and_overrides() {
        let cli = BenchCli::try_parse_from(["quic-waypipe-bench"]).expect("default parse");
        assert_eq!(cli.mode, BufferMode::DmabufXr24);
        assert_eq!(cli.pattern, LoadPattern::Plasma);
        assert_eq!(cli.resolution, ResolutionPreset::Hd1280x720);
        assert_eq!(cli.initial_dimensions(), (1280, 720));
        assert_eq!(cli.fps, 60);
        assert_eq!(cli.pacing, PacingMode::Fixed);
        assert!(!cli.strict_mode);
        assert!(!cli.json_stats);
    }

    #[test]
    fn cli_parses_all_modes_and_custom_dimensions() {
        let cli = BenchCli::try_parse_from([
            "quic-waypipe-bench",
            "--mode",
            "dmabuf-ar24",
            "--strict-mode",
            "--pattern",
            "entropy",
            "--resolution",
            "1920x1080",
            "--width",
            "1024",
            "--fps",
            "120",
            "--pacing",
            "frame-callback",
            "--duration",
            "10",
            "--stats-interval",
            "2",
            "--json-stats",
            "--no-hud-controls",
        ])
        .expect("full parse");

        assert_eq!(cli.mode, BufferMode::DmabufAr24);
        assert!(cli.strict_mode);
        assert_eq!(cli.pattern, LoadPattern::Entropy);
        assert_eq!(cli.initial_dimensions(), (1024, 1080));
        assert_eq!(cli.fps, 120);
        assert_eq!(cli.pacing, PacingMode::FrameCallback);
        assert_eq!(cli.duration, Some(10));
        assert_eq!(cli.stats_interval, 2);
        assert!(cli.json_stats);
        assert!(cli.no_hud_controls);
    }

    #[test]
    fn cli_rejects_out_of_range_fps_and_width() {
        assert!(BenchCli::try_parse_from(["quic-waypipe-bench", "--fps", "0"]).is_err());
        assert!(BenchCli::try_parse_from(["quic-waypipe-bench", "--fps", "241"]).is_err());
        assert!(BenchCli::try_parse_from(["quic-waypipe-bench", "--width", "100"]).is_err());
    }
}
