use std::time::Instant;

use tracing::info;

use quic_waypipe_core::profile::NetworkProfile;

/// Periodic local QUIC connection statistics snapshot sampled during an active session.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TelemetrySample {
    pub rtt_us: u64,
    pub min_rtt_us: u64,
    pub cwnd_bytes: u64,
    pub pacing_bps: Option<u64>,
    pub tx_bps: u64,
    pub sent_packets: u64,
    pub lost_packets: u64,
    pub congestion_events: u64,
    pub data_blocked: u64,
    pub stream_data_blocked: u64,
    pub udp_tx_datagrams: u64,
    pub udp_tx_ios: u64,
    pub udp_rx_datagrams: u64,
    pub udp_rx_ios: u64,
    pub acks_tx: u64,
    pub current_mtu: u16,
    pub black_holes_detected: u64,
}

/// Periodic QUIC connection statistics sampler.
pub struct TelemetrySampler {
    last_at: Instant,
    last_tx_bytes: u64,
}

impl TelemetrySampler {
    pub fn new(conn: &quinn::Connection) -> Self {
        let stats = conn.stats();
        Self {
            last_at: Instant::now(),
            last_tx_bytes: stats.udp_tx.bytes,
        }
    }

    pub fn sample(&mut self, conn: &quinn::Connection) -> TelemetrySample {
        let now = Instant::now();
        let dt = now.duration_since(self.last_at).as_secs_f64().max(0.05);
        let stats = conn.stats();
        let cc_metrics = conn.congestion_state().metrics();

        let delta_tx = stats.udp_tx.bytes.saturating_sub(self.last_tx_bytes);
        self.last_at = now;
        self.last_tx_bytes = stats.udp_tx.bytes;

        TelemetrySample {
            rtt_us: u64::try_from(stats.path.rtt.as_micros()).unwrap_or(u64::MAX),
            min_rtt_us: u64::try_from(stats.path.min_rtt.as_micros()).unwrap_or(u64::MAX),
            cwnd_bytes: stats.path.cwnd,
            pacing_bps: cc_metrics.pacing_rate,
            tx_bps: ((delta_tx as f64 * 8.0) / dt) as u64,
            sent_packets: stats.path.sent_packets,
            lost_packets: stats.path.lost_packets,
            congestion_events: stats.path.congestion_events,
            data_blocked: stats.frame_tx.data_blocked,
            stream_data_blocked: stats.frame_tx.stream_data_blocked,
            udp_tx_datagrams: stats.udp_tx.datagrams,
            udp_tx_ios: stats.udp_tx.ios,
            udp_rx_datagrams: stats.udp_rx.datagrams,
            udp_rx_ios: stats.udp_rx.ios,
            acks_tx: stats.frame_tx.acks,
            current_mtu: stats.path.current_mtu,
            black_holes_detected: stats.path.black_holes_detected,
        }
    }
}

/// Log a human-readable summary of the resolved startup profile.
pub fn log_resolved_profile(profile: &NetworkProfile) {
    info!(
        preset = ?profile.preset,
        compress = %profile.waypipe.compress,
        video = ?profile.waypipe.video,
        bulk_threshold_kb = profile.bridge.bulk_threshold_kb,
        audio_bitrate_kbps = profile.audio.bitrate_kbps,
        "resolved network profile"
    );
}
