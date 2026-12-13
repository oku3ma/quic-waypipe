use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use socket2::{Domain, Protocol, Socket, Type};
use tracing::{info, warn};

use crate::constants::{MIN_RECEIVE_WINDOW_BYTES, MIN_SEND_WINDOW_BYTES, OPUS_DATAGRAM_BUF_BYTES};
use crate::profile::{CongestionAlgorithm, NetworkProfile, ProfilePreset, QuicSettings};

/// Target kernel UDP send/receive socket buffer size (4 MiB) to prevent GSO/burst drops.
pub const TARGET_UDP_SOCKET_BUF_BYTES: usize = 4 * 1024 * 1024;

/// Threshold (1 MiB) below which a warning is logged about kernel `rmem_max`/`wmem_max` limits.
pub const WARN_UDP_SOCKET_BUF_BYTES: usize = 1024 * 1024;

/// Upper bound on runtime connection send window (64 MiB).
pub const MAX_SEND_WINDOW_BYTES: u64 = 64 * 1024 * 1024;

/// Upper bound on runtime connection receive window (128 MiB).
pub const MAX_RECEIVE_WINDOW_BYTES: u64 = 128 * 1024 * 1024;

/// Default QUIC handshake connect timeout for LAN/WAN and control RPCs.
pub const QUIC_CONNECT_TIMEOUT_DEFAULT: Duration = Duration::from_secs(5);

/// Extended QUIC handshake connect timeout for high-latency `Slow` profiles.
pub const QUIC_CONNECT_TIMEOUT_SLOW: Duration = Duration::from_secs(8);

/// Return the QUIC handshake connect timeout for the given network profile preset.
pub fn quic_connect_timeout(preset: ProfilePreset) -> Duration {
    match preset {
        ProfilePreset::Lan | ProfilePreset::Wan => QUIC_CONNECT_TIMEOUT_DEFAULT,
        ProfilePreset::Slow => QUIC_CONNECT_TIMEOUT_SLOW,
    }
}

fn format_timeout(d: Duration) -> String {
    if d.as_secs() >= 1 && d.subsec_millis() == 0 {
        format!("{}s", d.as_secs())
    } else if d.as_secs() >= 1 {
        format!("{:.1}s", d.as_secs_f64())
    } else {
        format!("{}ms", d.as_millis())
    }
}

/// Connect a QUIC client `Endpoint` to `addr` with an explicit handshake timeout.
pub async fn connect_with_timeout(
    endpoint: &quinn::Endpoint,
    addr: SocketAddr,
    server_name: &str,
    timeout: Duration,
    context_msg: &str,
) -> Result<quinn::Connection> {
    let connecting = endpoint
        .connect(addr, server_name)
        .context("failed initiating QUIC connect")?;
    match tokio::time::timeout(timeout, connecting).await {
        Ok(res) => res.with_context(|| context_msg.to_string()),
        Err(_) => Err(anyhow!(
            "{context_msg}: connection timed out after {} (server {addr} may not be running or is unreachable)",
            format_timeout(timeout)
        )),
    }
}

/// Build a QUIC `TransportConfig` from a resolved profile's QUIC settings.
pub fn build_transport_config(settings: &QuicSettings) -> Result<Arc<quinn::TransportConfig>> {
    let mut cfg = quinn::TransportConfig::default();
    cfg.max_idle_timeout(Some(
        Duration::from_millis(settings.max_idle_timeout_ms)
            .try_into()
            .context("invalid max_idle_timeout duration")?,
    ));
    cfg.keep_alive_interval(Some(Duration::from_millis(settings.keep_alive_ms)));

    match settings.congestion {
        CongestionAlgorithm::Cubic => {
            let mut cubic = quinn::congestion::CubicConfig::default();
            cubic.initial_window(settings.initial_window_bytes);
            cfg.congestion_controller_factory(Arc::new(cubic));
        }
        CongestionAlgorithm::Bbr => {
            let mut bbr = quinn::congestion::BbrConfig::default();
            bbr.initial_window(settings.initial_window_bytes);
            cfg.congestion_controller_factory(Arc::new(bbr));
        }
    }

    cfg.initial_rtt(Duration::from_millis(settings.initial_rtt_ms));
    cfg.stream_receive_window(settings.stream_receive_window_bytes.into());
    cfg.receive_window(
        quinn::VarInt::try_from(settings.receive_window_bytes)
            .context("invalid receive_window_bytes")?,
    );
    cfg.send_window(settings.send_window_bytes);
    cfg.initial_mtu(settings.initial_mtu);

    let mut mtu_cfg = quinn::MtuDiscoveryConfig::default();
    mtu_cfg.upper_bound(settings.mtu_upper_bound);
    cfg.mtu_discovery_config(Some(mtu_cfg));

    if settings.ack_eliciting_threshold.is_some() || settings.max_ack_delay_ms.is_some() {
        let mut ack_cfg = quinn::AckFrequencyConfig::default();
        if let Some(threshold) = settings.ack_eliciting_threshold {
            ack_cfg.ack_eliciting_threshold(threshold.into());
        }
        if let Some(delay_ms) = settings.max_ack_delay_ms {
            ack_cfg.max_ack_delay(Some(Duration::from_millis(delay_ms)));
        }
        cfg.ack_frequency_config(Some(ack_cfg));
    }

    cfg.datagram_receive_buffer_size(Some(OPUS_DATAGRAM_BUF_BYTES));
    cfg.datagram_send_buffer_size(OPUS_DATAGRAM_BUF_BYTES);
    cfg.enable_segmentation_offload(settings.enable_gso);
    cfg.max_concurrent_bidi_streams(256u32.into());
    cfg.max_concurrent_uni_streams(1024u32.into());
    Ok(Arc::new(cfg))
}

/// Build a QUIC `TransportConfig` tuned for WAN / mobile Wayland sessions.
pub fn build_wan_transport_config() -> Result<Arc<quinn::TransportConfig>> {
    let wan = NetworkProfile::from_preset(ProfilePreset::Wan);
    build_transport_config(&wan.quic)
}

/// Dynamically update live QUIC flow-control windows on an established connection.
pub fn apply_runtime_window_limits(
    conn: &quinn::Connection,
    send_window_bytes: u64,
    receive_window_bytes: u64,
) {
    let clamped_send = send_window_bytes.clamp(MIN_SEND_WINDOW_BYTES, MAX_SEND_WINDOW_BYTES);
    let clamped_recv = receive_window_bytes.clamp(MIN_RECEIVE_WINDOW_BYTES, MAX_RECEIVE_WINDOW_BYTES);
    if clamped_send != send_window_bytes || clamped_recv != receive_window_bytes {
        warn!(
            requested_send = send_window_bytes,
            applied_send = clamped_send,
            requested_recv = receive_window_bytes,
            applied_recv = clamped_recv,
            "clamped out-of-range runtime QUIC window limits"
        );
    }
    conn.set_send_window(clamped_send);
    match quinn::VarInt::try_from(clamped_recv) {
        Ok(rwnd) => conn.set_receive_window(rwnd),
        Err(err) => {
            warn!(
                applied_recv = clamped_recv,
                error = %err,
                "failed converting receive_window_bytes to quinn::VarInt"
            );
        }
    }
}

/// Bind a non-blocking UDP socket with enlarged `SO_RCVBUF`/`SO_SNDBUF` (4 MiB target).
pub fn bind_tuned_udp_socket(bind_addr: SocketAddr) -> Result<UdpSocket> {
    let sock = Socket::new(Domain::for_address(bind_addr), Type::DGRAM, Some(Protocol::UDP))
        .with_context(|| format!("failed creating UDP socket for {bind_addr}"))?;
    sock.set_nonblocking(true)
        .context("failed setting UDP socket nonblocking")?;
    let _ = sock.set_recv_buffer_size(TARGET_UDP_SOCKET_BUF_BYTES);
    let _ = sock.set_send_buffer_size(TARGET_UDP_SOCKET_BUF_BYTES);
    sock.bind(&bind_addr.into())
        .with_context(|| format!("failed to bind UDP socket on {bind_addr}"))?;

    let actual_rcv = sock.recv_buffer_size().unwrap_or(0);
    let actual_snd = sock.send_buffer_size().unwrap_or(0);
    let udp: UdpSocket = sock.into();
    let local_addr = udp
        .local_addr()
        .context("failed to read local_addr of newly bound UDP socket")?;

    info!(
        %local_addr,
        rcv_buf_bytes = actual_rcv,
        snd_buf_bytes = actual_snd,
        "bound tuned UDP socket"
    );
    if actual_rcv < WARN_UDP_SOCKET_BUF_BYTES || actual_snd < WARN_UDP_SOCKET_BUF_BYTES {
        warn!(
            %local_addr,
            rcv_buf_bytes = actual_rcv,
            snd_buf_bytes = actual_snd,
            "UDP socket buffer is below 1 MiB; consider raising net.core.rmem_max and net.core.wmem_max"
        );
    }

    Ok(udp)
}

/// Query the effective OS `SO_RCVBUF` and `SO_SNDBUF` sizes on an existing `UdpSocket`.
pub fn query_udp_buffer_sizes(udp: &UdpSocket) -> std::io::Result<(usize, usize)> {
    let sock_ref = socket2::SockRef::from(udp);
    Ok((sock_ref.recv_buffer_size()?, sock_ref.send_buffer_size()?))
}

/// Build a QUIC server `Endpoint` backed by a tuned UDP socket.
pub fn build_server_endpoint(
    server_cfg: quinn::ServerConfig,
    listen_addr: SocketAddr,
) -> Result<quinn::Endpoint> {
    let udp = bind_tuned_udp_socket(listen_addr)?;
    let runtime = quinn::default_runtime()
        .ok_or_else(|| anyhow!("no async runtime available for QUIC server endpoint"))?;
    quinn::Endpoint::new(quinn::EndpointConfig::default(), Some(server_cfg), udp, runtime)
        .with_context(|| format!("failed to create QUIC server endpoint on {listen_addr}"))
}

/// Build a QUIC client `Endpoint` backed by a tuned UDP socket.
pub fn build_client_endpoint(
    bind_addr: SocketAddr,
    client_cfg: quinn::ClientConfig,
) -> Result<quinn::Endpoint> {
    let udp = bind_tuned_udp_socket(bind_addr)?;
    let runtime = quinn::default_runtime()
        .ok_or_else(|| anyhow!("no async runtime available for QUIC client endpoint"))?;
    let mut endpoint =
        quinn::Endpoint::new(quinn::EndpointConfig::default(), None, udp, runtime)
            .with_context(|| format!("failed to create QUIC client endpoint on {bind_addr}"))?;
    endpoint.set_default_client_config(client_cfg);
    Ok(endpoint)
}

/// Bind a fresh tuned UDP socket and rebind the QUIC endpoint to migrate paths.
pub fn rebind_endpoint(endpoint: &quinn::Endpoint, bind_addr: SocketAddr) -> Result<SocketAddr> {
    let udp = bind_tuned_udp_socket(bind_addr)?;
    let local_addr = udp
        .local_addr()
        .context("failed to read local_addr of newly bound UDP socket")?;
    endpoint
        .rebind(udp)
        .context("failed to rebind QUIC endpoint to new UDP socket")?;
    Ok(local_addr)
}

/// Return an unspecified UDP bind address matching the IP family of the target peer.
pub fn unspecified_bind_addr(is_ipv6: bool) -> SocketAddr {
    if is_ipv6 {
        SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0)
    } else {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_quic_connect_timeout_presets() {
        assert_eq!(
            quic_connect_timeout(ProfilePreset::Lan),
            Duration::from_secs(5)
        );
        assert_eq!(
            quic_connect_timeout(ProfilePreset::Wan),
            Duration::from_secs(5)
        );
        assert_eq!(
            quic_connect_timeout(ProfilePreset::Slow),
            Duration::from_secs(8)
        );
    }

    #[test]
    fn test_format_timeout() {
        assert_eq!(format_timeout(Duration::from_secs(5)), "5s");
        assert_eq!(format_timeout(Duration::from_secs(8)), "8s");
        assert_eq!(format_timeout(Duration::from_millis(1500)), "1.5s");
        assert_eq!(format_timeout(Duration::from_millis(250)), "250ms");
    }
}
