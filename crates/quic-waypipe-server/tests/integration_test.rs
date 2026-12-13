use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::{BufMut, Bytes, BytesMut};
use clap::Parser;
use quinn::Endpoint;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{oneshot, watch};

use quic_waypipe_client::cli::ClientCli;
use quic_waypipe_client::client::{
    resolve_client_opts, run_client, ClientDiagnosticsContext, ClientOpts,
};
use quic_waypipe_core::config::{
    find_client_device, resolve_server_cert_paths, AppQuicOptions, DeviceQuicOptions,
};
use quic_waypipe_core::constants::AUDIO_STREAM_PRIORITY;
use quic_waypipe_core::control::{
    read_control_msg, write_control_msg, AudioMode, ControlMsg, ControlMsgReader, VideoErrorKind,
    VideoErrorSide,
};
use quic_waypipe_core::diagnostics::{
    dismiss_app_diagnostic, AppDiagnosticsFile, VideoDiagnosticKind,
};
use quic_waypipe_core::error_log::{ErrorLogFile, ErrorLogLevel};
use quic_waypipe_core::profile::{CongestionAlgorithm, NetworkProfile, ProfilePreset};
use quic_waypipe_core::rpc::{fetch_remote_app_icon, fetch_remote_apps};
use quic_waypipe_core::tls::{
    build_client_config, build_client_config_with_settings, build_server_config,
    build_server_config_with_settings,
};
use quic_waypipe_core::transport::{
    bind_tuned_udp_socket, build_client_endpoint, build_server_endpoint, connect_with_timeout,
    query_udp_buffer_sizes, rebind_endpoint, TARGET_UDP_SOCKET_BUF_BYTES,
};
use quic_waypipe_gui::desktop_install::local_icons_dir_for_applications_dir;
use quic_waypipe_gui::device_manager::{
    AddDeviceRequest, DeviceManager, SshAuth, REMOTE_PROVISION_OK_MARKER,
};
use quic_waypipe_gui::keygen::{generate_keypair_files, generate_keypair_files_with_sans};
use quic_waypipe_relay::telemetry::TelemetrySampler;
use quic_waypipe_relay::audio::{
    bridge_audio_pulse_stream, decode_datagrams_to_pcm_queue, decode_quic_to_pcm_channel,
    encode_pcm_channel_to_quic, encode_pcm_channel_to_quic_with_control,
    encode_pcm_queue_to_datagrams_with_control, read_opus_frame, write_audio_opus_dgram_header,
    write_audio_opus_header, write_audio_pulse_header, write_opus_frame, DropOldestQueue,
    OpusEncoderState, OpusRuntimeControl, MODE_AUDIO_OPUS, MODE_AUDIO_OPUS_DGRAM,
    MODE_AUDIO_PULSE, OPUS_CHANNELS, OPUS_DGRAM_DIR_MIC, OPUS_DGRAM_DIR_SPEAKER,
    OPUS_FRAME_PCM_SAMPLES, OPUS_FRAME_SAMPLES_PER_CH, OPUS_SAMPLE_RATE,
};
use quic_waypipe_relay::bridge_v1::bridge_uds_and_quic_v1;
use quic_waypipe_relay::bridge_v2::{
    bridge_uds_and_quic_v2, bridge_uds_and_quic_v2_with_control,
    bridge_uds_and_quic_v2_with_options, BridgeV2Options, VIDEO_INACTIVE_WARN_BUFFER_BYTES,
};
use quic_waypipe_relay::gpu::host_supports_waypipe_gpu;
use quic_waypipe_relay::wire::{
    read_wmsg_packet, read_wmsg_packet_with_headroom, StreamLane, WmsgHeader, WmsgType,
    DEFAULT_BULK_THRESHOLD_BYTES, DEFAULT_LANE_PRIORITIES, SERVER_INIT_HEADER_LEN,
};
use quic_waypipe_server::cli::ServerCli;
use quic_waypipe_server::server::{resolve_server_opts, run_server_with_ready, ServerOpts};

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &PathBuf {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn make_packet(msg_type: WmsgType, payload_bytes: &[u8]) -> Vec<u8> {
    let unpadded_len = 4 + payload_bytes.len();
    let wire_len = (unpadded_len + 3) & !3;
    let hdr = WmsgHeader::encode(unpadded_len, msg_type);
    let mut out = Vec::with_capacity(wire_len);
    out.extend_from_slice(&hdr.to_le_bytes());
    out.extend_from_slice(payload_bytes);
    out.resize(wire_len, 0);
    out
}

async fn setup_quic_pair(
    cert_dir: &TempDirGuard,
) -> (Endpoint, Endpoint, quinn::Connection, quinn::Connection) {
    let certs = generate_keypair_files(cert_dir.path(), "quic-waypipe-server").unwrap();
    let server_cfg =
        build_server_config(&certs.server_cert, &certs.server_key, &certs.client_cert).unwrap();
    let client_cfg =
        build_client_config(&certs.client_cert, &certs.client_key, &certs.server_cert).unwrap();

    let server_ep = Endpoint::server(server_cfg, "127.0.0.1:0".parse().unwrap()).unwrap();
    let server_addr = server_ep.local_addr().unwrap();

    let mut client_ep = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    client_ep.set_default_client_config(client_cfg);

    let accept_fut = async {
        let inc = server_ep.accept().await.unwrap();
        inc.await.unwrap()
    };
    let connect_fut = async {
        client_ep
            .connect(server_addr, "quic-waypipe-server")
            .unwrap()
            .await
            .unwrap()
    };

    let (server_conn, client_conn) = tokio::join!(accept_fut, connect_fut);
    (server_ep, client_ep, server_conn, client_conn)
}

#[tokio::test]
async fn test_wire_header_parsing_and_framing() {
    let mut stream_bytes = Vec::new();
    let mut expected = Vec::new();

    for tag in 0u8..=23u8 {
        let msg_type = WmsgType::from_tag(tag);
        assert_eq!(msg_type.tag(), tag);
        // Deliberately test unpadded lengths that cross 4-byte padding boundaries.
        let body = vec![tag.wrapping_add(0x41); (tag as usize % 5) + 1];
        let pkt = make_packet(msg_type, &body);
        assert_eq!(pkt.len() % 4, 0);
        stream_bytes.extend_from_slice(&pkt);
        expected.push((msg_type, 4 + body.len(), pkt));
    }

    assert_eq!(WmsgType::Protocol.lane(), StreamLane::Lane0Control);
    assert_eq!(WmsgType::InjectRIDs.lane(), StreamLane::Lane0Control);
    assert_eq!(WmsgType::OpenFile.lane(), StreamLane::Lane0Control);
    assert_eq!(WmsgType::Close.lane(), StreamLane::Lane0Control);
    assert_eq!(WmsgType::BufferFill.lane(), StreamLane::Lane0Control);
    assert_eq!(WmsgType::BufferDiff.lane(), StreamLane::Lane0Control);
    assert_eq!(WmsgType::SignalTimeline.lane(), StreamLane::Lane0Control);
    assert_eq!(WmsgType::SendDMAVidPacket.lane(), StreamLane::Lane0Control);
    assert_eq!(WmsgType::PipeTransfer.lane(), StreamLane::Lane2Bulk);
    assert_eq!(WmsgType::PipeShutdownR.lane(), StreamLane::Lane2Bulk);
    assert_eq!(WmsgType::PipeShutdownW.lane(), StreamLane::Lane2Bulk);

    assert!(WmsgType::PipeTransfer.is_async_pipe_msg());
    assert!(WmsgType::PipeShutdownR.is_async_pipe_msg());
    assert!(WmsgType::PipeShutdownW.is_async_pipe_msg());
    assert!(!WmsgType::Protocol.is_async_pipe_msg());
    assert!(WmsgType::Close.needs_pipe_barrier());
    assert!(WmsgType::Restart.needs_pipe_barrier());
    assert!(!WmsgType::Protocol.needs_pipe_barrier());
    assert!(WmsgType::OpenIRPipe.is_pipe_open());
    assert!(WmsgType::OpenIWPipe.is_pipe_open());
    assert!(WmsgType::OpenRWPipe.is_pipe_open());

    let small_buf_hdr = WmsgHeader::parse(WmsgHeader::encode(1024, WmsgType::BufferDiff)).unwrap();
    assert_eq!(
        small_buf_hdr.classify_lane(DEFAULT_BULK_THRESHOLD_BYTES),
        StreamLane::Lane0Control
    );
    let large_buf_hdr =
        WmsgHeader::parse(WmsgHeader::encode(DEFAULT_BULK_THRESHOLD_BYTES, WmsgType::BufferFill))
            .unwrap();
    assert_eq!(
        large_buf_hdr.classify_lane(DEFAULT_BULK_THRESHOLD_BYTES),
        StreamLane::Lane0Control
    );

    let mut cursor = std::io::Cursor::new(stream_bytes.clone());
    for (exp_type, exp_unpadded, exp_pkt) in &expected {
        let (hdr, pkt) = read_wmsg_packet(&mut cursor)
            .await
            .unwrap()
            .expect("expected packet");
        assert_eq!(hdr.msg_type, *exp_type);
        assert_eq!(hdr.unpadded_len, *exp_unpadded);
        assert_eq!(hdr.wire_len, exp_pkt.len());
        assert_eq!(pkt.as_ref(), exp_pkt.as_slice());
    }

    // Verify zero-copy headroom packet reader preserves leading headroom + exact payload bytes.
    let mut cursor_hr = std::io::Cursor::new(stream_bytes);
    for (exp_type, _, exp_pkt) in expected {
        let (hdr, buf) = read_wmsg_packet_with_headroom(&mut cursor_hr, 28)
            .await
            .unwrap()
            .expect("expected headroom packet");
        assert_eq!(hdr.msg_type, exp_type);
        assert_eq!(buf.len(), 28 + exp_pkt.len());
        assert_eq!(&buf[28..], exp_pkt.as_slice());
    }

    // Clean EOF at packet boundary returns None.
    assert!(read_wmsg_packet(&mut cursor).await.unwrap().is_none());

    // Invalid unpadded length < 4 returns error.
    let bad_hdr = WmsgHeader::encode(3, WmsgType::Protocol);
    assert!(WmsgHeader::parse(bad_hdr).is_err());
}

#[tokio::test]
async fn test_mtls_keygen_and_handshake() {
    let dir_a = TempDirGuard::new("qwp-mtls-a");
    let dir_b = TempDirGuard::new("qwp-mtls-b");

    let (_server_ep, _client_ep, server_conn, client_conn) = setup_quic_pair(&dir_a).await;
    assert_eq!(
        server_conn
            .handshake_data()
            .unwrap()
            .downcast::<quinn::crypto::rustls::HandshakeData>()
            .unwrap()
            .protocol
            .as_deref(),
        Some(b"quic-waypipe/1".as_slice())
    );
    server_conn.close(0u32.into(), b"ok");
    client_conn.close(0u32.into(), b"ok");

    // Verify untrusted client certificate from dir_b is rejected by server trusting dir_a.
    let certs_a = generate_keypair_files(dir_a.path(), "quic-waypipe-server").unwrap();
    let certs_b = generate_keypair_files(dir_b.path(), "quic-waypipe-server").unwrap();
    let server_cfg = build_server_config(
        &certs_a.server_cert,
        &certs_a.server_key,
        &certs_a.client_cert,
    )
    .unwrap();
    let rogue_client_cfg = build_client_config(
        &certs_b.client_cert,
        &certs_b.client_key,
        &certs_a.server_cert,
    )
    .unwrap();

    let server_ep = Endpoint::server(server_cfg, "127.0.0.1:0".parse().unwrap()).unwrap();
    let server_addr = server_ep.local_addr().unwrap();
    let mut rogue_ep = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    rogue_ep.set_default_client_config(rogue_client_cfg);

    let accept_task = tokio::spawn(async move {
        let inc = server_ep.accept().await.expect("expected incoming connection");
        inc.await
    });

    let connect_res = tokio::time::timeout(
        Duration::from_secs(3),
        rogue_ep
            .connect(server_addr, "quic-waypipe-server")
            .unwrap(),
    )
    .await
    .unwrap();

    // Server must reject the untrusted client certificate.
    let server_res = tokio::time::timeout(Duration::from_secs(3), accept_task)
        .await
        .expect("server accept timed out")
        .expect("accept task panicked");
    assert!(
        server_res.is_err(),
        "server must reject untrusted client certificate during mTLS handshake"
    );

    // In TLS 1.3, client connect() may finish before server sends bad_certificate alert,
    // so verify any resulting connection is immediately closed with an error.
    if let Ok(conn) = connect_res {
        let close_err = tokio::time::timeout(Duration::from_secs(3), conn.closed())
            .await
            .expect("client connection did not close after server rejection");
        assert!(
            matches!(close_err, quinn::ConnectionError::ConnectionClosed(_)),
            "expected TLS alert ConnectionClosed on rogue client, got {close_err:?}"
        );
    }
}

#[tokio::test]
async fn test_phase1_single_stream_multi_connection_bridge() {
    let dir = TempDirGuard::new("qwp-v1");
    let (_server_ep, _client_ep, server_conn, client_conn) = setup_quic_pair(&dir).await;

    let srv_sock = dir.path().join("srv.sock");
    let cli_sock = dir.path().join("cli.sock");
    let srv_listener = UnixListener::bind(&srv_sock).unwrap();
    let cli_listener = UnixListener::bind(&cli_sock).unwrap();

    let accept_task = tokio::spawn(async move {
        for _ in 0..2 {
            let (uds, _) = srv_listener.accept().await.unwrap();
            let (s, r) = server_conn.open_bi().await.unwrap();
            tokio::spawn(async move {
                bridge_uds_and_quic_v1(uds, s, r).await.unwrap();
            });
        }
    });

    let client_bridge_task = tokio::spawn(async move {
        for _ in 0..2 {
            let (s, r) = client_conn.accept_bi().await.unwrap();
            let (uds, _) = cli_listener.accept().await.unwrap();
            tokio::spawn(async move {
                bridge_uds_and_quic_v1(uds, s, r).await.unwrap();
            });
        }
    });

    // Open two concurrent simulated UDS connections like GTK/Qt apps do.
    let mut s1 = UnixStream::connect(&srv_sock).await.unwrap();
    let mut s2 = UnixStream::connect(&srv_sock).await.unwrap();
    let mut c1 = UnixStream::connect(&cli_sock).await.unwrap();
    let mut c2 = UnixStream::connect(&cli_sock).await.unwrap();

    let payload1 = b"channel-1-wayland-hello";
    let payload2 = b"channel-2-wayland-surface";
    s1.write_all(payload1).await.unwrap();
    s2.write_all(payload2).await.unwrap();
    s1.shutdown().await.unwrap();
    s2.shutdown().await.unwrap();

    let mut r1 = Vec::new();
    let mut r2 = Vec::new();
    c1.read_to_end(&mut r1).await.unwrap();
    c2.read_to_end(&mut r2).await.unwrap();

    // Since accept_bi order between two simultaneous connections can interleave, verify set equality.
    let mut received = vec![r1, r2];
    received.sort();
    let mut expected = vec![payload1.to_vec(), payload2.to_vec()];
    expected.sort();
    assert_eq!(received, expected);

    c1.shutdown().await.unwrap();
    c2.shutdown().await.unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(2), accept_task).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), client_bridge_task).await;
}

#[tokio::test]
async fn test_phase2_multistream_ordering_and_pipe_isolation() {
    let dir = TempDirGuard::new("qwp-v2");
    let (_server_ep, _client_ep, server_conn, client_conn) = setup_quic_pair(&dir).await;

    let (srv_uds_a, srv_uds_b) = UnixStream::pair().unwrap();
    let (cli_uds_a, mut cli_uds_b) = UnixStream::pair().unwrap();

    let mut srv_lanes: [Option<(quinn::SendStream, quinn::RecvStream)>; 2] = [None, None];
    for idx in 0u8..2u8 {
        let (mut s, r) = server_conn.open_bi().await.unwrap();
        s.write_all(&[idx]).await.unwrap();
        srv_lanes[idx as usize] = Some((s, r));
    }

    let mut cli_lanes: [Option<(quinn::SendStream, quinn::RecvStream)>; 2] = [None, None];
    for _ in 0..2 {
        let (cs, mut cr) = client_conn.accept_bi().await.unwrap();
        let mut tag = [0u8; 1];
        cr.read_exact(&mut tag).await.unwrap();
        cli_lanes[tag[0] as usize] = Some((cs, cr));
    }

    let srv_bridge = tokio::spawn(async move {
        bridge_uds_and_quic_v2(
            srv_uds_b,
            srv_lanes[0].take().unwrap(),
            srv_lanes[1].take().unwrap(),
            true,
        )
        .await
        .unwrap()
    });
    let cli_bridge = tokio::spawn(async move {
        bridge_uds_and_quic_v2(
            cli_uds_a,
            cli_lanes[0].take().unwrap(),
            cli_lanes[1].take().unwrap(),
            false,
        )
        .await
        .unwrap()
    });

    // Craft realistic waypipe server -> client traffic sequence spanning all 4 lanes:
    // - Lane 0: OpenFile, InjectRIDs, Protocol (commit), OpenIRPipe, Protocol (fast)
    // - Lane 1: BufferDiff (16 KiB < 256 KiB threshold)
    // - Lane 2: BufferFill (512 KiB >= 256 KiB threshold) + PipeTransfer (512 KiB)
    // - Lane 3: SendDMAVidPacket (video frame)
    let init_hdr = [0x8c, 0x0a, 0x01, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    let pkt_open_file = make_packet(WmsgType::OpenFile, b"FILE1");
    let pkt_inject = make_packet(WmsgType::InjectRIDs, b"RID1");
    let pkt_buf_diff_small = make_packet(WmsgType::BufferDiff, &vec![0xAA; 16 * 1024]);
    let pkt_buf_fill_large = make_packet(WmsgType::BufferFill, &vec![0xBB; 512 * 1024]);
    let pkt_vid_frame = make_packet(WmsgType::SendDMAVidPacket, &vec![0xDD; 32 * 1024]);
    let pkt_commit = make_packet(WmsgType::Protocol, b"COMMIT_SURFACE");
    let pkt_open_pipe = make_packet(WmsgType::OpenIRPipe, b"PIPE1");
    let pkt_pipe_xfer = make_packet(WmsgType::PipeTransfer, &vec![0xCC; 512 * 1024]);
    let pkt_ping_proto = make_packet(WmsgType::Protocol, b"FAST_PROTOCOL_EVENT");

    let mut srv_uds_a = srv_uds_a;
    let write_task = tokio::spawn(async move {
        srv_uds_a.write_all(&init_hdr).await.unwrap();
        srv_uds_a.write_all(&pkt_open_file).await.unwrap();
        srv_uds_a.write_all(&pkt_inject).await.unwrap();
        srv_uds_a.write_all(&pkt_buf_diff_small).await.unwrap();
        srv_uds_a.write_all(&pkt_buf_fill_large).await.unwrap();
        srv_uds_a.write_all(&pkt_vid_frame).await.unwrap();
        srv_uds_a.write_all(&pkt_commit).await.unwrap();
        srv_uds_a.write_all(&pkt_open_pipe).await.unwrap();
        srv_uds_a.write_all(&pkt_pipe_xfer).await.unwrap();
        srv_uds_a.write_all(&pkt_ping_proto).await.unwrap();
        srv_uds_a.shutdown().await.unwrap();
    });

    // Read on client UDS and verify exact header + dependency ordering across all 4 lanes.
    let mut got_init = [0u8; SERVER_INIT_HEADER_LEN];
    cli_uds_b.read_exact(&mut got_init).await.unwrap();
    assert_eq!(got_init, init_hdr);

    let mut received_types = Vec::new();
    while let Some((hdr, pkt)) = read_wmsg_packet(&mut cli_uds_b).await.unwrap() {
        received_types.push((hdr.msg_type, pkt));
    }

    let pos = |pred: &dyn Fn(&(WmsgType, Bytes)) -> bool| -> usize {
        received_types.iter().position(pred).unwrap()
    };
    let idx_open_file = pos(&|(t, _)| *t == WmsgType::OpenFile);
    let idx_inject = pos(&|(t, _)| *t == WmsgType::InjectRIDs);
    let idx_buf_diff = pos(&|(t, _)| *t == WmsgType::BufferDiff);
    let idx_buf_fill = pos(&|(t, _)| *t == WmsgType::BufferFill);
    let idx_vid_frame = pos(&|(t, _)| *t == WmsgType::SendDMAVidPacket);
    let idx_commit = pos(&|(t, p)| *t == WmsgType::Protocol && p.windows(14).any(|w| w == b"COMMIT_SURFACE"));
    let idx_open_pipe = pos(&|(t, _)| *t == WmsgType::OpenIRPipe);
    let idx_pipe_xfer = pos(&|(t, _)| *t == WmsgType::PipeTransfer);
    let idx_fast_proto = pos(&|(t, p)| *t == WmsgType::Protocol && p.windows(19).any(|w| w == b"FAST_PROTOCOL_EVENT"));

    assert!(idx_open_file < idx_inject);
    assert!(idx_inject < idx_buf_diff);
    assert!(idx_buf_diff < idx_buf_fill, "Small BufferDiff (L1) MUST precede later BufferFill (L2)");
    assert!(idx_buf_fill < idx_vid_frame, "BufferFill (L2) MUST precede later SendDMAVidPacket (L3)");
    assert!(idx_vid_frame < idx_commit, "SendDMAVidPacket on Lane 3 MUST complete before commit");
    assert!(idx_open_pipe < idx_pipe_xfer, "OpenIRPipe MUST complete before PipeTransfer");
    assert_eq!(received_types.len(), 9);
    let _ = idx_fast_proto;

    cli_uds_b.shutdown().await.unwrap();
    drop(cli_uds_b);

    tokio::time::timeout(Duration::from_secs(5), write_task)
        .await
        .expect("write_task timed out")
        .unwrap();
    let srv_stats = tokio::time::timeout(Duration::from_secs(5), srv_bridge)
        .await
        .expect("srv_bridge timed out")
        .unwrap();
    let cli_stats = tokio::time::timeout(Duration::from_secs(5), cli_bridge)
        .await
        .expect("cli_bridge timed out")
        .unwrap();

    // Verify Option A lanes carried the expected packet counts (Ordered Core = 8, Async Pipe = 1).
    assert_eq!(srv_stats.outbound[0].pkts, 8);
    assert_eq!(srv_stats.outbound[1].pkts, 0);
    assert_eq!(srv_stats.outbound[2].pkts, 1); // PipeTransfer (512 KiB)
    assert_eq!(srv_stats.outbound[3].pkts, 0);
    assert_eq!(cli_stats.inbound, srv_stats.outbound);
}

#[tokio::test]
async fn test_connection_migration_udp_rebind() {
    let dir = TempDirGuard::new("qwp-migrate");
    let (_server_ep, client_ep, server_conn, client_conn) = setup_quic_pair(&dir).await;
    let old_addr = client_ep.local_addr().unwrap();

    let (mut srv_send, mut srv_recv) = server_conn.open_bi().await.unwrap();
    srv_send.write_all(b"before-migration").await.unwrap();
    let (mut cli_send, mut cli_recv) = client_conn.accept_bi().await.unwrap();
    let mut buf = [0u8; 16];
    cli_recv.read_exact(&mut buf).await.unwrap();
    assert_eq!(&buf, b"before-migration");

    // Rebind client endpoint to a brand-new UDP socket (simulates IP/port change / NAT rebind).
    let new_addr = rebind_endpoint(&client_ep, "127.0.0.1:0".parse().unwrap()).unwrap();
    assert_ne!(old_addr, new_addr);

    // Continue bidirectional traffic on the already-open stream after migration.
    cli_send.write_all(b"after-migration-c2s").await.unwrap();
    let mut c2s_buf = [0u8; 19];
    srv_recv.read_exact(&mut c2s_buf).await.unwrap();
    assert_eq!(&c2s_buf, b"after-migration-c2s");

    srv_send.write_all(b"after-migration-s2c").await.unwrap();
    let mut s2c_buf = [0u8; 19];
    cli_recv.read_exact(&mut s2c_buf).await.unwrap();
    assert_eq!(&s2c_buf, b"after-migration-s2c");

    srv_send.finish().unwrap();
    cli_send.finish().unwrap();
}

#[tokio::test]
async fn test_e2e_with_real_waypipe_binary() {
    // Skip gracefully only if `waypipe` is somehow missing in PATH; in this workspace waypipe 0.11.3 is installed.
    let waypipe_path = PathBuf::from("waypipe");
    let dir = TempDirGuard::new("qwp-e2e");
    let certs = generate_keypair_files(dir.path(), "quic-waypipe-server").unwrap();

    // Start a mock local Wayland compositor that responds to `wl_display#1.sync(new_id=3)` with `wl_callback#3.done(42)`.
    let comp_sock = dir.path().join("local-wayland-0");
    let comp_listener = UnixListener::bind(&comp_sock).unwrap();

    let comp_task = tokio::spawn(async move {
        let (mut stream, _) = comp_listener.accept().await.unwrap();
        let mut seen = Vec::new();
        let mut buf = [0u8; 256];
        // Wait until we see wl_display#1.sync (opcode 0, size 12, new_id 3 -> 01 00 00 00 00 00 0c 00 03 00 00 00)
        loop {
            let n = stream.read(&mut buf).await.unwrap();
            if n == 0 {
                break;
            }
            seen.extend_from_slice(&buf[..n]);
            if seen.windows(12).any(|w| {
                w == [1, 0, 0, 0, 0, 0, 12, 0, 3, 0, 0, 0]
            }) {
                // Send wl_callback#3.done(callback_data = 42) + wl_display#1.delete_id(id = 3)
                let mut reply = Vec::new();
                reply.extend_from_slice(&3u32.to_le_bytes()); // obj wl_callback#3
                reply.extend_from_slice(&0u16.to_le_bytes()); // opcode 0 = done
                reply.extend_from_slice(&12u16.to_le_bytes()); // size 12
                reply.extend_from_slice(&42u32.to_le_bytes()); // callback_data = 42

                reply.extend_from_slice(&1u32.to_le_bytes()); // obj wl_display#1
                reply.extend_from_slice(&1u16.to_le_bytes()); // opcode 1 = delete_id
                reply.extend_from_slice(&12u16.to_le_bytes()); // size 12
                reply.extend_from_slice(&3u32.to_le_bytes()); // id = 3
                stream.write_all(&reply).await.unwrap();
                break;
            }
        }
        // Keep socket alive briefly until remote closes.
        let mut sink = [0u8; 64];
        let _ = tokio::time::timeout(Duration::from_secs(2), stream.read(&mut sink)).await;
    });

    let (ready_tx, ready_rx) = oneshot::channel::<SocketAddr>();
    let srv_opts = ServerOpts {
        listen: "127.0.0.1:0".parse().unwrap(),
        cert: certs.server_cert.clone(),
        key: certs.server_key.clone(),
        client_ca: certs.client_cert.clone(),
        waypipe_bin: waypipe_path.clone(),
        socket_dir: dir.path().to_path_buf(),
    };
    let server_task = tokio::spawn(async move {
        let _ = run_server_with_ready(srv_opts, Some(ready_tx)).await;
    });
    let server_addr = ready_rx.await.unwrap();

    // Child app running under `waypipe server` connects to WAYLAND_DISPLAY, sends get_registry + sync, and asserts callback_data == 42!
    let app_script = r#"
import os, socket, struct
assert "DISPLAY" not in os.environ, f"remote X11 DISPLAY leaked: {os.environ.get('DISPLAY')}"
disp = os.environ["WAYLAND_DISPLAY"]
if not os.path.isabs(disp):
    disp = os.path.join(os.environ["XDG_RUNTIME_DIR"], disp)
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.connect(disp)
# wl_display#1.get_registry(new_id=2) + wl_display#1.sync(new_id=3)
msg = struct.pack("<IHHI", 1, 1, 12, 2) + struct.pack("<IHHI", 1, 0, 12, 3)
s.sendall(msg)
s.settimeout(5.0)
buf = b""
while len(buf) < 12:
    chunk = s.recv(64)
    if not chunk:
        raise RuntimeError("EOF waiting for wl_callback.done")
    buf += chunk
obj, op, sz, data = struct.unpack("<IHHI", buf[:12])
assert (obj, op, sz, data) == (3, 0, 12, 42), f"unexpected reply: {(obj, op, sz, data)}"
s.close()
"#;

    let cli_opts = ClientOpts {
        connect: server_addr,
        server_name: "quic-waypipe-server".to_string(),
        cert: certs.client_cert.clone(),
        key: certs.client_key.clone(),
        server_ca: certs.server_cert.clone(),
        waypipe_bin: waypipe_path.clone(),
        socket_dir: dir.path().to_path_buf(),
        profile: None,
        compress: Some("lz4".to_string()),
        no_gpu: true,
        video: None,
        threads: None,
        display: Some(
            dir.path()
                .join("remote-wl-0")
                .to_string_lossy()
                .into_owned(),
        ),
        single_stream: false, // Test Phase 2 multi-stream bridge end-to-end with real waypipe!
        bulk_threshold_kb: Some(256),
        audio: AudioMode::None,
        audio_mic: false,
        audio_bitrate_kbps: Some(96),
        xwayland: false,
        congestion: None,
        waypipe_debug: false,
        command: vec![
            "python3".to_string(),
            "-c".to_string(),
            app_script.to_string(),
        ],
        local_wayland_display: Some(comp_sock.to_string_lossy().into_owned()),
        local_pulse_server: None,
        local_pulse_cookie: None,
        diagnostics_ctx: None,
        force_reconfigure: false,
        confirm_dialog_bin_override: None,
    };

    let exit_code = tokio::time::timeout(Duration::from_secs(15), run_client(cli_opts))
        .await
        .expect("E2E client timed out")
        .expect("E2E client failed");
    assert_eq!(exit_code, 0, "remote Wayland round-trip app must exit 0");

    comp_task.await.unwrap();
    server_task.abort();

    // Verify automatic `--no-gpu` fallback when Vulkan driver is unavailable and `no_gpu: false`.
    let prev_icd = std::env::var_os("VK_ICD_FILENAMES");
    let prev_drv = std::env::var_os("VK_DRIVER_FILES");
    std::env::set_var("VK_ICD_FILENAMES", "/nonexistent");
    std::env::set_var("VK_DRIVER_FILES", "/nonexistent");
    assert!(
        !host_supports_waypipe_gpu(),
        "host_supports_waypipe_gpu must return false when no Vulkan ICD is available"
    );

    let comp_sock_auto = dir.path().join("local-wayland-auto");
    let comp_listener_auto = UnixListener::bind(&comp_sock_auto).unwrap();
    let comp_task_auto = tokio::spawn(async move {
        let (mut stream, _) = comp_listener_auto.accept().await.unwrap();
        let mut seen = Vec::new();
        let mut buf = [0u8; 256];
        loop {
            let n = stream.read(&mut buf).await.unwrap();
            if n == 0 {
                break;
            }
            seen.extend_from_slice(&buf[..n]);
            if seen.windows(12).any(|w| w == [1, 0, 0, 0, 0, 0, 12, 0, 3, 0, 0, 0]) {
                let mut reply = Vec::new();
                reply.extend_from_slice(&3u32.to_le_bytes());
                reply.extend_from_slice(&0u16.to_le_bytes());
                reply.extend_from_slice(&12u16.to_le_bytes());
                reply.extend_from_slice(&42u32.to_le_bytes());
                reply.extend_from_slice(&1u32.to_le_bytes());
                reply.extend_from_slice(&1u16.to_le_bytes());
                reply.extend_from_slice(&12u16.to_le_bytes());
                reply.extend_from_slice(&3u32.to_le_bytes());
                stream.write_all(&reply).await.unwrap();
                break;
            }
        }
        let mut sink = [0u8; 64];
        let _ = tokio::time::timeout(Duration::from_secs(2), stream.read(&mut sink)).await;
    });

    let (ready_tx_auto, ready_rx_auto) = oneshot::channel::<SocketAddr>();
    let srv_opts_auto = ServerOpts {
        listen: "127.0.0.1:0".parse().unwrap(),
        cert: certs.server_cert.clone(),
        key: certs.server_key.clone(),
        client_ca: certs.client_cert.clone(),
        waypipe_bin: waypipe_path.clone(),
        socket_dir: dir.path().to_path_buf(),
    };
    let srv_task_auto = tokio::spawn(async move {
        let _ = run_server_with_ready(srv_opts_auto, Some(ready_tx_auto)).await;
    });
    let server_addr_auto = ready_rx_auto.await.unwrap();

    let cli_opts_auto = ClientOpts {
        connect: server_addr_auto,
        server_name: "quic-waypipe-server".to_string(),
        cert: certs.client_cert,
        key: certs.client_key,
        server_ca: certs.server_cert,
        waypipe_bin: waypipe_path,
        socket_dir: dir.path().to_path_buf(),
        profile: None,
        compress: Some("lz4".to_string()),
        no_gpu: false,
        video: None,
        threads: None,
        display: Some(
            dir.path()
                .join("remote-wl-auto")
                .to_string_lossy()
                .into_owned(),
        ),
        single_stream: false,
        bulk_threshold_kb: Some(256),
        audio: AudioMode::None,
        audio_mic: false,
        audio_bitrate_kbps: Some(96),
        xwayland: false,
        congestion: None,
        waypipe_debug: false,
        command: vec![
            "python3".to_string(),
            "-c".to_string(),
            app_script.to_string(),
        ],
        local_wayland_display: Some(comp_sock_auto.to_string_lossy().into_owned()),
        local_pulse_server: None,
        local_pulse_cookie: None,
        diagnostics_ctx: None,
        force_reconfigure: false,
        confirm_dialog_bin_override: None,
    };

    let auto_exit = tokio::time::timeout(Duration::from_secs(15), run_client(cli_opts_auto))
        .await
        .expect("Auto no-gpu E2E client timed out")
        .expect("Auto no-gpu E2E client failed");
    assert_eq!(auto_exit, 0, "auto `--no-gpu` fallback E2E must exit 0");

    match prev_icd {
        Some(v) => std::env::set_var("VK_ICD_FILENAMES", v),
        None => std::env::remove_var("VK_ICD_FILENAMES"),
    }
    match prev_drv {
        Some(v) => std::env::set_var("VK_DRIVER_FILES", v),
        None => std::env::remove_var("VK_DRIVER_FILES"),
    }

    comp_task_auto.await.unwrap();
    srv_task_auto.abort();
}

#[tokio::test]
async fn test_server_reports_missing_waypipe_or_fast_exit_cleanly() {
    let dir = TempDirGuard::new("qwp-err");
    let certs = generate_keypair_files(dir.path(), "quic-waypipe-server").unwrap();

    // Dummy compositor listener so local `waypipe client` is independent of host env.
    let comp_sock = dir.path().join("dummy-wayland-0");
    let _comp_listener = UnixListener::bind(&comp_sock).unwrap();

    // Case 1: Server configured with a non-existent `waypipe` binary.
    let (ready_tx_1, ready_rx_1) = oneshot::channel::<SocketAddr>();
    let srv_opts_1 = ServerOpts {
        listen: "127.0.0.1:0".parse().unwrap(),
        cert: certs.server_cert.clone(),
        key: certs.server_key.clone(),
        client_ca: certs.client_cert.clone(),
        waypipe_bin: PathBuf::from("/nonexistent/waypipe"),
        socket_dir: dir.path().to_path_buf(),
    };
    let srv_task_1 = tokio::spawn(async move {
        let _ = run_server_with_ready(srv_opts_1, Some(ready_tx_1)).await;
    });
    let server_addr_1 = ready_rx_1.await.unwrap();

    let cli_opts_1 = ClientOpts {
        connect: server_addr_1,
        server_name: "quic-waypipe-server".to_string(),
        cert: certs.client_cert.clone(),
        key: certs.client_key.clone(),
        server_ca: certs.server_cert.clone(),
        waypipe_bin: PathBuf::from("waypipe"),
        socket_dir: dir.path().to_path_buf(),
        profile: None,
        compress: Some("lz4".to_string()),
        no_gpu: true,
        video: None,
        threads: None,
        display: None,
        single_stream: false,
        bulk_threshold_kb: Some(256),
        audio: AudioMode::None,
        audio_mic: false,
        audio_bitrate_kbps: Some(96),
        xwayland: false,
        congestion: None,
        waypipe_debug: false,
        command: vec!["true".to_string()],
        local_wayland_display: Some(comp_sock.to_string_lossy().into_owned()),
        local_pulse_server: None,
        local_pulse_cookie: None,
        diagnostics_ctx: None,
        force_reconfigure: false,
        confirm_dialog_bin_override: None,
    };

    let err = tokio::time::timeout(Duration::from_secs(10), run_client(cli_opts_1))
        .await
        .expect("Case 1 timed out")
        .expect_err("expected missing server waypipe error");
    let err_msg = format!("{err:#}");
    assert!(
        err_msg.contains("server rejected session: failed to spawn waypipe server"),
        "expected clean server error message, got: {err_msg}"
    );
    srv_task_1.abort();

    // Case 2: Remote command exits immediately with non-zero status (`false`).
    let (ready_tx_2, ready_rx_2) = oneshot::channel::<SocketAddr>();
    let srv_opts_2 = ServerOpts {
        listen: "127.0.0.1:0".parse().unwrap(),
        cert: certs.server_cert.clone(),
        key: certs.server_key.clone(),
        client_ca: certs.client_cert.clone(),
        waypipe_bin: PathBuf::from("waypipe"),
        socket_dir: dir.path().to_path_buf(),
    };
    let srv_task_2 = tokio::spawn(async move {
        let _ = run_server_with_ready(srv_opts_2, Some(ready_tx_2)).await;
    });
    let server_addr_2 = ready_rx_2.await.unwrap();

    let cli_opts_2 = ClientOpts {
        connect: server_addr_2,
        server_name: "quic-waypipe-server".to_string(),
        cert: certs.client_cert,
        key: certs.client_key,
        server_ca: certs.server_cert,
        waypipe_bin: PathBuf::from("waypipe"),
        socket_dir: dir.path().to_path_buf(),
        profile: None,
        compress: Some("lz4".to_string()),
        no_gpu: true,
        video: None,
        threads: None,
        display: Some(
            dir.path()
                .join("remote-wl-fast-exit")
                .to_string_lossy()
                .into_owned(),
        ),
        single_stream: false,
        bulk_threshold_kb: Some(256),
        audio: AudioMode::None,
        audio_mic: false,
        audio_bitrate_kbps: Some(96),
        xwayland: false,
        congestion: None,
        waypipe_debug: false,
        command: vec!["false".to_string()],
        local_wayland_display: Some(comp_sock.to_string_lossy().into_owned()),
        local_pulse_server: None,
        local_pulse_cookie: None,
        diagnostics_ctx: None,
        force_reconfigure: false,
        confirm_dialog_bin_override: None,
    };

    let code = tokio::time::timeout(Duration::from_secs(10), run_client(cli_opts_2))
        .await
        .expect("Case 2 timed out")
        .expect("expected clean SessionExit instead of closed by peer: 0");
    assert_eq!(code, 1, "expected exit code 1 from `false`");
    srv_task_2.abort();
}

#[tokio::test]
async fn test_audio_method_a_pulse_uds_proxy() {
    let dir = TempDirGuard::new("qwp-audio-a");
    let certs = generate_keypair_files(dir.path(), "quic-waypipe-server").unwrap();

    // Dummy compositor listener for local `waypipe client`.
    let comp_sock = dir.path().join("dummy-wayland-0");
    let _comp_listener = UnixListener::bind(&comp_sock).unwrap();

    // Mock client-side PulseAudio/PipeWire daemon UDS socket + 256-byte cookie.
    let local_pulse_sock = dir.path().join("local-pulse-native");
    let pulse_listener = UnixListener::bind(&local_pulse_sock).unwrap();
    let expected_cookie: Vec<u8> = (0u16..256).map(|i| (i.wrapping_mul(7) & 0xff) as u8).collect();

    let pulse_daemon_task = tokio::spawn(async move {
        let (mut stream, _) = pulse_listener.accept().await.unwrap();
        let mut hello = [0u8; 28];
        stream.read_exact(&mut hello).await.unwrap();
        assert_eq!(&hello, b"PULSE_PLAYBACK_HELLO_COOKIE\n");
        stream.write_all(b"PULSE_MIC_AND_SINK_READY!\n").await.unwrap();

        let mut ping = [0u8; 12];
        stream.read_exact(&mut ping).await.unwrap();
        assert_eq!(&ping, b"PING_MIC_48K");
        stream.write_all(b"PONG_SPK_48K").await.unwrap();
        stream.shutdown().await.unwrap();
    });

    let (ready_tx, ready_rx) = oneshot::channel::<SocketAddr>();
    let srv_opts = ServerOpts {
        listen: "127.0.0.1:0".parse().unwrap(),
        cert: certs.server_cert.clone(),
        key: certs.server_key.clone(),
        client_ca: certs.client_cert.clone(),
        waypipe_bin: PathBuf::from("waypipe"),
        socket_dir: dir.path().to_path_buf(),
    };
    let srv_task = tokio::spawn(async move {
        let _ = run_server_with_ready(srv_opts, Some(ready_tx)).await;
    });
    let server_addr = ready_rx.await.unwrap();

    let app_script = r#"
import os, socket

pulse_server = os.environ["PULSE_SERVER"]
assert pulse_server.startswith("unix:"), f"unexpected PULSE_SERVER: {pulse_server}"
sock_path = pulse_server[len("unix:"):]

cookie_path = os.environ["PULSE_COOKIE"]
with open(cookie_path, "rb") as f:
    cookie = f.read()
expected_cookie = bytes((i * 7) & 0xff for i in range(256))
assert cookie == expected_cookie, f"cookie mismatch: len={len(cookie)}"

s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.settimeout(5.0)
s.connect(sock_path)
s.sendall(b"PULSE_PLAYBACK_HELLO_COOKIE\n")

ack = b""
while len(ack) < 26:
    chunk = s.recv(64)
    if not chunk:
        raise RuntimeError("EOF waiting for mock PulseAudio ack")
    ack += chunk
assert ack == b"PULSE_MIC_AND_SINK_READY!\n", f"unexpected ack: {ack!r}"

s.sendall(b"PING_MIC_48K")
pong = b""
while len(pong) < 12:
    chunk = s.recv(64)
    if not chunk:
        raise RuntimeError("EOF waiting for pong")
    pong += chunk
assert pong == b"PONG_SPK_48K", f"unexpected pong: {pong!r}"
s.close()
"#;

    let cli_opts = ClientOpts {
        connect: server_addr,
        server_name: "quic-waypipe-server".to_string(),
        cert: certs.client_cert,
        key: certs.client_key,
        server_ca: certs.server_cert,
        waypipe_bin: PathBuf::from("waypipe"),
        socket_dir: dir.path().to_path_buf(),
        profile: None,
        compress: Some("lz4".to_string()),
        no_gpu: true,
        video: None,
        threads: None,
        display: Some(
            dir.path()
                .join("remote-wl-audio-a")
                .to_string_lossy()
                .into_owned(),
        ),
        single_stream: false,
        bulk_threshold_kb: Some(256),
        audio: AudioMode::Pulse,
        audio_mic: false,
        audio_bitrate_kbps: Some(96),
        xwayland: false,
        congestion: None,
        waypipe_debug: false,
        command: vec![
            "python3".to_string(),
            "-c".to_string(),
            app_script.to_string(),
        ],
        local_wayland_display: Some(comp_sock.to_string_lossy().into_owned()),
        local_pulse_server: Some(local_pulse_sock),
        local_pulse_cookie: Some(expected_cookie),
        diagnostics_ctx: None,
        force_reconfigure: false,
        confirm_dialog_bin_override: None,
    };

    let exit_code = tokio::time::timeout(Duration::from_secs(15), run_client(cli_opts))
        .await
        .expect("Method A E2E client timed out")
        .expect("Method A E2E client failed");
    assert_eq!(exit_code, 0, "Method A remote app must exit 0");

    tokio::time::timeout(Duration::from_secs(5), pulse_daemon_task)
        .await
        .expect("mock pulse daemon timed out")
        .unwrap();
    srv_task.abort();
}

fn generate_stereo_sine_frames(freq_hz: f32, frame_count: usize, amp: f32) -> Vec<Vec<i16>> {
    let mut frames = Vec::with_capacity(frame_count);
    let mut sample_idx: usize = 0;
    for _ in 0..frame_count {
        let mut frame = Vec::with_capacity(OPUS_FRAME_PCM_SAMPLES);
        for _ in 0..OPUS_FRAME_SAMPLES_PER_CH {
            let t = sample_idx as f32 / OPUS_SAMPLE_RATE as f32;
            let val = (2.0 * std::f32::consts::PI * freq_hz * t).sin() * amp;
            let s = val.round().clamp(i16::MIN as f32, i16::MAX as f32) as i16;
            for _ in 0..OPUS_CHANNELS {
                frame.push(s);
            }
            sample_idx += 1;
        }
        frames.push(frame);
    }
    frames
}

fn frame_rms(pcm: &[i16]) -> f64 {
    let sum_sq: f64 = pcm.iter().map(|&s| (s as f64) * (s as f64)).sum();
    (sum_sq / (pcm.len().max(1) as f64)).sqrt()
}

#[tokio::test]
async fn test_audio_method_b_opus_bidirectional_and_plc() {
    let dir = TempDirGuard::new("qwp-audio-b");
    let (_server_ep, _client_ep, server_conn, client_conn) = setup_quic_pair(&dir).await;

    // 1. Bidirectional Opus streaming over a single MODE_AUDIO_OPUS QUIC BiStream:
    //    - Speaker (Server -> Client): 96 kbps LowDelay, 440 Hz stereo sine wave
    //    - Mic     (Client -> Server): 64 kbps VoIP, 880 Hz stereo sine wave
    let (mut srv_send, srv_recv) = server_conn.open_bi().await.unwrap();
    write_audio_opus_header(&mut srv_send, true).await.unwrap();

    let (cli_send, mut cli_recv) = client_conn.accept_bi().await.unwrap();
    let mut hdr = [0u8; 2];
    tokio::io::AsyncReadExt::read_exact(&mut cli_recv, &mut hdr)
        .await
        .unwrap();
    assert_eq!(hdr, [MODE_AUDIO_OPUS, 1]);

    let frame_count = 10usize;
    let spk_frames = generate_stereo_sine_frames(440.0, frame_count, 12_000.0);
    let mic_frames = generate_stereo_sine_frames(880.0, frame_count, 10_000.0);

    let (srv_spk_tx, srv_spk_rx) = tokio::sync::mpsc::channel::<Vec<i16>>(16);
    let (cli_spk_tx, mut cli_spk_rx) = tokio::sync::mpsc::channel::<Vec<i16>>(16);
    let (cli_mic_tx, cli_mic_rx) = tokio::sync::mpsc::channel::<Vec<i16>>(16);
    let (srv_mic_tx, mut srv_mic_rx) = tokio::sync::mpsc::channel::<Vec<i16>>(16);

    for f in spk_frames {
        srv_spk_tx.send(f).await.unwrap();
    }
    drop(srv_spk_tx);

    for f in mic_frames {
        cli_mic_tx.send(f).await.unwrap();
    }
    drop(cli_mic_tx);

    let (enc_spk, dec_spk, enc_mic, dec_mic) = tokio::time::timeout(
        Duration::from_secs(5),
        async {
            tokio::join!(
                async {
                    encode_pcm_channel_to_quic(srv_spk_rx, srv_send, 96, false)
                        .await
                        .unwrap()
                },
                async {
                    decode_quic_to_pcm_channel(cli_recv, cli_spk_tx)
                        .await
                        .unwrap()
                },
                async {
                    encode_pcm_channel_to_quic(cli_mic_rx, cli_send, 64, true)
                        .await
                        .unwrap()
                },
                async {
                    decode_quic_to_pcm_channel(srv_recv, srv_mic_tx)
                        .await
                        .unwrap()
                },
            )
        },
    )
    .await
    .expect("bidirectional Opus streaming timed out");

    assert_eq!(enc_spk, frame_count as u64);
    assert_eq!(dec_spk, frame_count as u64);
    assert_eq!(enc_mic, frame_count as u64);
    assert_eq!(dec_mic, frame_count as u64);

    let mut spk_decoded = Vec::new();
    while let Some(frame) = cli_spk_rx.recv().await {
        assert_eq!(frame.len(), OPUS_FRAME_PCM_SAMPLES);
        spk_decoded.push(frame);
    }
    assert_eq!(spk_decoded.len(), frame_count);
    assert!(
        frame_rms(&spk_decoded[frame_count - 1]) > 500.0,
        "decoded speaker frame should carry audio energy"
    );

    let mut mic_decoded = Vec::new();
    while let Some(frame) = srv_mic_rx.recv().await {
        assert_eq!(frame.len(), OPUS_FRAME_PCM_SAMPLES);
        mic_decoded.push(frame);
    }
    assert_eq!(mic_decoded.len(), frame_count);
    assert!(
        frame_rms(&mic_decoded[frame_count - 1]) > 500.0,
        "decoded mic frame should carry audio energy"
    );

    // 2. Verify Packet Loss Concealment (PLC): send seq = 0, 1, 4 (dropping 2 and 3).
    let (mut plc_send, _plc_srv_recv) = server_conn.open_bi().await.unwrap();

    let plc_source = generate_stereo_sine_frames(440.0, 5, 12_000.0);
    let mut enc = OpusEncoderState::new(96, false).unwrap();
    let encoded_packets: Vec<Vec<u8>> = plc_source
        .iter()
        .map(|f| enc.encode_frame(f).unwrap())
        .collect();

    for seq in [0u64, 1, 4] {
        write_opus_frame(&mut plc_send, seq, &encoded_packets[seq as usize])
            .await
            .unwrap();
    }
    plc_send.finish().unwrap();

    let (_plc_cli_send, plc_recv) = client_conn.accept_bi().await.unwrap();

    let (plc_tx, mut plc_rx) = tokio::sync::mpsc::channel::<Vec<i16>>(16);
    let plc_out_count = tokio::time::timeout(
        Duration::from_secs(5),
        decode_quic_to_pcm_channel(plc_recv, plc_tx),
    )
    .await
    .expect("PLC decode timed out")
    .unwrap();
    assert_eq!(plc_out_count, 5, "expected 3 received + 2 PLC synthesized frames");

    let mut plc_frames = Vec::new();
    while let Some(frame) = plc_rx.recv().await {
        assert_eq!(frame.len(), OPUS_FRAME_PCM_SAMPLES);
        plc_frames.push(frame);
    }
    assert_eq!(plc_frames.len(), 5);
    assert!(
        frame_rms(&plc_frames[2]) > 100.0 && frame_rms(&plc_frames[3]) > 100.0,
        "PLC frames 2 and 3 must synthesize non-zero waveform continuity (rms: {}, {})",
        frame_rms(&plc_frames[2]),
        frame_rms(&plc_frames[3])
    );
}

#[tokio::test]
async fn test_profile_transport_handshake_cubic_and_bbr() {
    let dir = TempDirGuard::new("qwp-prof-hs");
    let certs = generate_keypair_files(dir.path(), "quic-waypipe-server").unwrap();

    let mut lan_cubic = NetworkProfile::from_preset(ProfilePreset::Lan);
    lan_cubic.quic.congestion = CongestionAlgorithm::Cubic;
    let configs = [
        lan_cubic,
        NetworkProfile::from_preset(ProfilePreset::Lan),
        NetworkProfile::from_preset(ProfilePreset::Slow),
    ];

    for profile in configs {
        let server_cfg = build_server_config_with_settings(
            &certs.server_cert,
            &certs.server_key,
            &certs.client_cert,
            &profile.quic,
        )
        .unwrap();
        let client_cfg = build_client_config_with_settings(
            &certs.client_cert,
            &certs.client_key,
            &certs.server_cert,
            &profile.quic,
        )
        .unwrap();

        let server_ep =
            build_server_endpoint(server_cfg, "127.0.0.1:0".parse().unwrap()).unwrap();
        let server_addr = server_ep.local_addr().unwrap();
        let client_ep =
            build_client_endpoint("127.0.0.1:0".parse().unwrap(), client_cfg).unwrap();

        let accept_fut = async { server_ep.accept().await.unwrap().await.unwrap() };
        let connect_fut = async {
            client_ep
                .connect(server_addr, "quic-waypipe-server")
                .unwrap()
                .await
                .unwrap()
        };
        let (srv_conn, cli_conn) = tokio::join!(accept_fut, connect_fut);
        let (mut s, _) = srv_conn.open_bi().await.unwrap();
        let (_, mut r) = cli_conn.accept_bi().await.unwrap();
        s.write_all(b"ok").await.unwrap();
        let mut buf = [0u8; 2];
        r.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"ok");
        srv_conn.close(0u32.into(), b"done");
        cli_conn.close(0u32.into(), b"done");
    }
}

#[tokio::test]
async fn test_live_bridge_v2_dynamic_threshold_and_priorities() {
    let dir = TempDirGuard::new("qwp-dyn-v2");
    let (_server_ep, _client_ep, server_conn, client_conn) = setup_quic_pair(&dir).await;

    let (mut srv_uds_a, srv_uds_b) = UnixStream::pair().unwrap();
    let (cli_uds_a, mut cli_uds_b) = UnixStream::pair().unwrap();

    let mut srv_lanes: [Option<(quinn::SendStream, quinn::RecvStream)>; 2] = [None, None];
    for idx in 0u8..2u8 {
        let (mut s, r) = server_conn.open_bi().await.unwrap();
        s.write_all(&[idx]).await.unwrap();
        srv_lanes[idx as usize] = Some((s, r));
    }

    let mut cli_lanes: [Option<(quinn::SendStream, quinn::RecvStream)>; 2] = [None, None];
    for _ in 0..2 {
        let (cs, mut cr) = client_conn.accept_bi().await.unwrap();
        let mut tag = [0u8; 1];
        cr.read_exact(&mut tag).await.unwrap();
        cli_lanes[tag[0] as usize] = Some((cs, cr));
    }

    let threshold = Arc::new(AtomicUsize::new(256 * 1024));
    let (prio_tx, prio_rx) = watch::channel(DEFAULT_LANE_PRIORITIES);

    let threshold_srv = Arc::clone(&threshold);
    let prio_rx_srv = prio_rx.clone();
    let srv_bridge = tokio::spawn(async move {
        bridge_uds_and_quic_v2_with_control(
            srv_uds_b,
            srv_lanes[0].take().unwrap(),
            srv_lanes[1].take().unwrap(),
            true,
            1,
            threshold_srv,
            Some(prio_rx_srv),
        )
        .await
        .unwrap()
    });

    let cli_bridge = tokio::spawn(async move {
        bridge_uds_and_quic_v2_with_control(
            cli_uds_a,
            cli_lanes[0].take().unwrap(),
            cli_lanes[1].take().unwrap(),
            false,
            1,
            Arc::new(AtomicUsize::new(256 * 1024)),
            Some(prio_rx),
        )
        .await
        .unwrap()
    });

    let init_hdr = [0x8c, 0x0a, 0x01, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    let diff_128k_a = make_packet(WmsgType::BufferDiff, &vec![0x11; 128 * 1024]);
    let sync_pkt = make_packet(WmsgType::Protocol, b"SYNC_1");
    let diff_128k_b = make_packet(WmsgType::BufferDiff, &vec![0x22; 128 * 1024]);
    let pipe_pkt = make_packet(WmsgType::PipeTransfer, &vec![0x33; 64 * 1024]);

    srv_uds_a.write_all(&init_hdr).await.unwrap();
    srv_uds_a.write_all(&diff_128k_a).await.unwrap();
    srv_uds_a.write_all(&sync_pkt).await.unwrap();

    // Confirm client received init header, first 128 KiB diff, and sync packet.
    let mut got_init = [0u8; SERVER_INIT_HEADER_LEN];
    cli_uds_b.read_exact(&mut got_init).await.unwrap();
    assert_eq!(got_init, init_hdr);
    let (h1, _) = read_wmsg_packet(&mut cli_uds_b).await.unwrap().unwrap();
    assert_eq!(h1.msg_type, WmsgType::BufferDiff);
    let (h_sync, _) = read_wmsg_packet(&mut cli_uds_b).await.unwrap().unwrap();
    assert_eq!(h_sync.msg_type, WmsgType::Protocol);

    // Hot-swap bulk threshold down to 64 KiB and update lane priorities while bridge is running.
    threshold.store(64 * 1024, Ordering::Relaxed);
    prio_tx.send([100, 35, 5, 60]).unwrap();

    srv_uds_a.write_all(&diff_128k_b).await.unwrap();
    srv_uds_a.write_all(&pipe_pkt).await.unwrap();
    srv_uds_a.shutdown().await.unwrap();

    let (h2, pkt2) = read_wmsg_packet(&mut cli_uds_b).await.unwrap().unwrap();
    assert_eq!(h2.msg_type, WmsgType::BufferDiff);
    assert_eq!(pkt2.as_ref(), diff_128k_b.as_slice());
    let (h3, pkt3) = read_wmsg_packet(&mut cli_uds_b).await.unwrap().unwrap();
    assert_eq!(h3.msg_type, WmsgType::PipeTransfer);
    assert_eq!(pkt3.as_ref(), pipe_pkt.as_slice());
    assert!(read_wmsg_packet(&mut cli_uds_b).await.unwrap().is_none());

    cli_uds_b.shutdown().await.unwrap();
    drop(cli_uds_b);

    let srv_stats = tokio::time::timeout(Duration::from_secs(5), srv_bridge)
        .await
        .expect("srv_bridge timed out")
        .unwrap();
    let cli_stats = tokio::time::timeout(Duration::from_secs(5), cli_bridge)
        .await
        .expect("cli_bridge timed out")
        .unwrap();

    // Option A keeps both BufferDiffs and Protocol on Ordered Core (index 0) without demoting
    // large BufferDiffs to Lane 2, while PipeTransfer uses Async Pipe (index 2).
    assert_eq!(srv_stats.outbound[0].pkts, 3);
    assert_eq!(srv_stats.outbound[1].pkts, 0);
    assert_eq!(srv_stats.outbound[2].pkts, 1);
    assert_eq!(srv_stats.outbound[3].pkts, 0);
    assert_eq!(cli_stats.inbound, srv_stats.outbound);
}

#[tokio::test]
async fn test_live_opus_runtime_control_updates() {
    let dir = TempDirGuard::new("qwp-dyn-opus");
    let (_server_ep, _client_ep, server_conn, client_conn) = setup_quic_pair(&dir).await;

    let (mut srv_send, _) = server_conn.open_bi().await.unwrap();
    write_audio_opus_header(&mut srv_send, false).await.unwrap();
    let (_, mut cli_recv) = client_conn.accept_bi().await.unwrap();
    let mut hdr = [0u8; 2];
    cli_recv.read_exact(&mut hdr).await.unwrap();
    assert_eq!(hdr, [MODE_AUDIO_OPUS, 0]);

    let initial_ctrl = OpusRuntimeControl {
        bitrate_kbps: 96,
        packet_loss_perc: 0,
        dtx: false,
    };
    let (ctrl_tx, ctrl_rx) = watch::channel(initial_ctrl);
    let (prio_tx, prio_rx) = watch::channel(90i32);

    let (pcm_tx, pcm_rx) = tokio::sync::mpsc::channel::<Vec<i16>>(16);
    let (dec_tx, mut dec_rx) = tokio::sync::mpsc::channel::<Vec<i16>>(16);

    let enc_task = tokio::spawn(async move {
        encode_pcm_channel_to_quic_with_control(
            pcm_rx,
            srv_send,
            initial_ctrl,
            false,
            Some(ctrl_rx),
            Some(prio_rx),
        )
        .await
        .unwrap()
    });
    let dec_task =
        tokio::spawn(async move { decode_quic_to_pcm_channel(cli_recv, dec_tx).await.unwrap() });

    let frames = generate_stereo_sine_frames(440.0, 10, 12_000.0);
    for f in frames.iter().take(5) {
        pcm_tx.send(f.clone()).await.unwrap();
    }
    for _ in 0..5 {
        let decoded = tokio::time::timeout(Duration::from_secs(3), dec_rx.recv())
            .await
            .expect("timed out receiving initial Opus frames")
            .unwrap();
        assert_eq!(decoded.len(), OPUS_FRAME_PCM_SAMPLES);
    }

    // Live-update bitrate, expected packet loss %, DTX, and QUIC stream priority mid-stream.
    ctrl_tx
        .send(OpusRuntimeControl {
            bitrate_kbps: 32,
            packet_loss_perc: 15,
            dtx: true,
        })
        .unwrap();
    prio_tx.send(95).unwrap();

    for f in frames.iter().skip(5) {
        pcm_tx.send(f.clone()).await.unwrap();
    }
    drop(pcm_tx);

    let mut tail_decoded = Vec::new();
    while let Some(decoded) = tokio::time::timeout(Duration::from_secs(3), dec_rx.recv())
        .await
        .expect("timed out receiving post-update Opus frames")
    {
        tail_decoded.push(decoded);
    }
    assert_eq!(tail_decoded.len(), 5);
    assert!(frame_rms(&tail_decoded[4]) > 500.0);

    assert_eq!(enc_task.await.unwrap(), 10);
    assert_eq!(dec_task.await.unwrap(), 10);
}

#[tokio::test]
async fn test_auto_profile_probe_and_e2e_waypipe() {
    let waypipe_path = PathBuf::from("waypipe");
    let dir = TempDirGuard::new("qwp-auto-e2e");
    let certs = generate_keypair_files(dir.path(), "quic-waypipe-server").unwrap();

    let comp_sock = dir.path().join("local-wayland-auto-probe");
    let comp_listener = UnixListener::bind(&comp_sock).unwrap();

    let comp_task = tokio::spawn(async move {
        let (mut stream, _) = comp_listener.accept().await.unwrap();
        let mut seen = Vec::new();
        let mut buf = [0u8; 256];
        loop {
            let n = stream.read(&mut buf).await.unwrap();
            if n == 0 {
                break;
            }
            seen.extend_from_slice(&buf[..n]);
            if seen.windows(12).any(|w| w == [1, 0, 0, 0, 0, 0, 12, 0, 3, 0, 0, 0]) {
                let mut reply = Vec::new();
                reply.extend_from_slice(&3u32.to_le_bytes());
                reply.extend_from_slice(&0u16.to_le_bytes());
                reply.extend_from_slice(&12u16.to_le_bytes());
                reply.extend_from_slice(&42u32.to_le_bytes());
                reply.extend_from_slice(&1u32.to_le_bytes());
                reply.extend_from_slice(&1u16.to_le_bytes());
                reply.extend_from_slice(&12u16.to_le_bytes());
                reply.extend_from_slice(&3u32.to_le_bytes());
                stream.write_all(&reply).await.unwrap();
                break;
            }
        }
        let mut sink = [0u8; 64];
        let _ = tokio::time::timeout(Duration::from_secs(2), stream.read(&mut sink)).await;
    });

    let (ready_tx, ready_rx) = oneshot::channel::<SocketAddr>();
    let srv_opts = ServerOpts {
        listen: "127.0.0.1:0".parse().unwrap(),
        cert: certs.server_cert.clone(),
        key: certs.server_key.clone(),
        client_ca: certs.client_cert.clone(),
        waypipe_bin: waypipe_path.clone(),
        socket_dir: dir.path().to_path_buf(),
    };
    let srv_task = tokio::spawn(async move {
        let _ = run_server_with_ready(srv_opts, Some(ready_tx)).await;
    });
    let server_addr = ready_rx.await.unwrap();

    let app_script = r#"
import os, socket, struct
disp = os.environ["WAYLAND_DISPLAY"]
if not os.path.isabs(disp):
    disp = os.path.join(os.environ["XDG_RUNTIME_DIR"], disp)
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.connect(disp)
msg = struct.pack("<IHHI", 1, 1, 12, 2) + struct.pack("<IHHI", 1, 0, 12, 3)
s.sendall(msg)
s.settimeout(5.0)
buf = b""
while len(buf) < 12:
    chunk = s.recv(64)
    if not chunk:
        raise RuntimeError("EOF waiting for wl_callback.done")
    buf += chunk
obj, op, sz, data = struct.unpack("<IHHI", buf[:12])
assert (obj, op, sz, data) == (3, 0, 12, 42), f"unexpected reply: {(obj, op, sz, data)}"
s.close()
"#;

    let cli_opts = ClientOpts {
        connect: server_addr,
        server_name: "quic-waypipe-server".to_string(),
        cert: certs.client_cert,
        key: certs.client_key,
        server_ca: certs.server_cert,
        waypipe_bin: waypipe_path,
        socket_dir: dir.path().to_path_buf(),
        profile: Some(ProfilePreset::Wan),
        compress: None,
        no_gpu: true,
        video: None,
        threads: Some(2),
        display: Some(
            dir.path()
                .join("remote-wl-auto-probe")
                .to_string_lossy()
                .into_owned(),
        ),
        single_stream: false,
        bulk_threshold_kb: None,
        audio: AudioMode::None,
        audio_mic: false,
        audio_bitrate_kbps: None,
        xwayland: false,
        congestion: None,
        waypipe_debug: false,
        command: vec![
            "python3".to_string(),
            "-c".to_string(),
            app_script.to_string(),
        ],
        local_wayland_display: Some(comp_sock.to_string_lossy().into_owned()),
        local_pulse_server: None,
        local_pulse_cookie: None,
        diagnostics_ctx: None,
        force_reconfigure: false,
        confirm_dialog_bin_override: None,
    };

    let exit_code = tokio::time::timeout(Duration::from_secs(15), run_client(cli_opts))
        .await
        .expect("Auto profile E2E timed out")
        .expect("Auto profile E2E failed");
    assert_eq!(exit_code, 0);

    comp_task.await.unwrap();
    srv_task.abort();
}

#[tokio::test]
async fn test_probe_and_telemetry_sampler_over_quic() {
    let dir = TempDirGuard::new("qwp-probe-stats");
    let (_server_ep, _client_ep, server_conn, client_conn) = setup_quic_pair(&dir).await;

    let srv_conn_clone = server_conn.clone();
    let srv_task = tokio::spawn(async move {
        let mut sampler = TelemetrySampler::new(&srv_conn_clone);
        let (mut srv_send, _) = srv_conn_clone.open_bi().await.unwrap();
        let payload = vec![0u8; 256 * 1024];
        srv_send.write_all(&payload).await.unwrap();
        srv_send.finish().unwrap();
        let _ = srv_send.stopped().await;
        sampler.sample(&srv_conn_clone)
    });

    let (_, mut cli_recv) = client_conn.accept_bi().await.unwrap();
    let received = tokio::time::timeout(Duration::from_secs(5), cli_recv.read_to_end(512 * 1024))
        .await
        .expect("QUIC stream read timed out")
        .unwrap();
    assert_eq!(received.len(), 256 * 1024);

    let srv_sample = srv_task.await.unwrap();
    let rtt_ms = client_conn.rtt().as_secs_f64() * 1000.0;
    assert!(rtt_ms < 50.0);
    assert!(srv_sample.sent_packets > 0);
    assert!(srv_sample.pacing_bps.is_some());
}

fn test_env_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

struct EnvRestoreGuard {
    key: &'static str,
    prev: Option<std::ffi::OsString>,
}

impl EnvRestoreGuard {
    fn set(key: &'static str, val: &str) -> Self {
        let prev = std::env::var_os(key);
        std::env::set_var(key, val);
        Self { key, prev }
    }
}

impl Drop for EnvRestoreGuard {
    fn drop(&mut self) {
        match &self.prev {
            Some(v) => std::env::set_var(self.key, v),
            None => std::env::remove_var(self.key),
        }
    }
}

struct RemotePidCleanup(PathBuf);

impl Drop for RemotePidCleanup {
    fn drop(&mut self) {
        let server_dir = self.0.join("server");
        let kill_pid_file = |pid_file: &std::path::Path| {
            if let Ok(pid_str) = std::fs::read_to_string(pid_file) {
                if let Ok(pid) = pid_str.trim().parse::<u32>() {
                    let _ = std::process::Command::new("kill")
                        .arg("-9")
                        .arg(pid.to_string())
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .status();
                }
            }
        };
        kill_pid_file(&server_dir.join("server.pid"));
        if let Ok(entries) = std::fs::read_dir(&server_dir) {
            for entry in entries.flatten() {
                if entry.path().is_dir() {
                    kill_pid_file(&entry.path().join("server.pid"));
                }
            }
        }
    }
}

fn make_executable_script(path: &std::path::Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, body).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

struct ChildGuard(Option<std::process::Child>);

impl ChildGuard {
    fn new(child: std::process::Child) -> Self {
        Self(Some(child))
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(ref mut child) = self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn find_free_udp_port() -> u16 {
    let sock = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    sock.local_addr().unwrap().port()
}

fn build_mock_ssh_script(
    script_path: &std::path::Path,
    remote_cfg_dir: &std::path::Path,
    remote_desktop_dir: &std::path::Path,
    remote_icon_dir: Option<&std::path::Path>,
    expected_password: Option<&str>,
) {
    let pw_check = if let Some(pw) = expected_password {
        format!(
            r#"if [ -n "${{SSH_ASKPASS:-}}" ]; then
  PW=$("$SSH_ASKPASS")
  if [ "$PW" != "{pw}" ]; then
    echo "askpass mismatch: $PW" >&2
    exit 2
  fi
fi"#
        )
    } else {
        String::new()
    };
    let icon_export = if let Some(dir) = remote_icon_dir {
        format!("export QWP_ICON_DIRS=\"{}\"", dir.display())
    } else {
        String::new()
    };
    make_executable_script(
        script_path,
        &format!(
            r#"#!/bin/sh
set -eu
for arg in "$@"; do
  if [ "$arg" = "-i" ]; then
    echo "unexpected -i key flag passed to ssh" >&2
    exit 99
  fi
done
{pw_check}
export QWP_DISABLE_SYSTEMD=1
export QWP_REMOTE_CONFIG_DIR="{}"
export QWP_DESKTOP_DIRS="{}"
{icon_export}
exec /bin/sh -s
"#,
            remote_cfg_dir.display(),
            remote_desktop_dir.display(),
        ),
    );
}

#[tokio::test]
async fn test_device_provisioning_cert_reissue_and_deletion_with_mock_ssh() {
    let dir = TempDirGuard::new("qwp-dev-ssh");
    let cfg_dir = dir.path().join("local-config");
    let apps_dir = dir.path().join("local-apps");
    let remote_cfg_dir = dir.path().join("remote-config");
    let remote_desktop_dir = dir.path().join("remote-desktop");
    std::fs::create_dir_all(&remote_cfg_dir).unwrap();
    std::fs::create_dir_all(&remote_desktop_dir).unwrap();
    let _pid_guard = RemotePidCleanup(remote_cfg_dir.clone());

    std::fs::write(
        remote_desktop_dir.join("app1.desktop"),
        "[Desktop Entry]\nType=Application\nName=Sample App 1\nExec=/usr/bin/true\n",
    )
    .unwrap();
    std::fs::write(
        remote_desktop_dir.join("app2.desktop"),
        "[Desktop Entry]\nType=Application\nName=Sample App 2\nExec=/usr/bin/false\n",
    )
    .unwrap();

    let mock_ssh = dir.path().join("mock-ssh.sh");
    build_mock_ssh_script(
        &mock_ssh,
        &remote_cfg_dir,
        &remote_desktop_dir,
        None,
        Some("test-ssh-pass"),
    );

    let quic_port = find_free_udp_port();
    let qwp_srv_bin = PathBuf::from(env!("CARGO_BIN_EXE_quic-waypipe-server"));
    let client_bin = PathBuf::from("/usr/local/bin/quic-waypipe-client");
    let mut manager = DeviceManager::load_or_init(cfg_dir.clone(), apps_dir.clone()).unwrap();
    let auth = SshAuth {
        password: Some("test-ssh-pass".to_string()),
        ssh_bin: mock_ssh.clone(),
        strict_host_key_checking: false,
    };

    // 1. Add remote device via SSH provisioning
    let device = manager
        .add_device(
            AddDeviceRequest {
                name: "Mock Remote".to_string(),
                host: "127.0.0.1".to_string(),
                quic_port,
                ssh_user: "tester".to_string(),
                ssh_port: 2222,
                server_name: None,
                remote_bin: Some(qwp_srv_bin.to_string_lossy().into_owned()),
            },
            &auth,
        )
        .unwrap();

    let remote_dev_dir = remote_cfg_dir.join("server");
    assert!(remote_dev_dir.join("server-cert.pem").exists());
    assert!(remote_dev_dir.join("client-cert.pem").exists());
    let pid_before: u32 = std::fs::read_to_string(remote_dev_dir.join("server.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();

    // Verify mTLS connection works using both device.server_name AND device.host ("127.0.0.1" SAN)
    let apps = fetch_remote_apps(
        device.connect_addr().unwrap(),
        "127.0.0.1",
        &device.client_cert_path(),
        &device.client_key_path(),
        &device.server_ca_path(),
    )
    .await
    .unwrap();
    assert_eq!(apps.len(), 2);

    // Install two apps locally for this device
    let d1 = manager
        .install_app(&device.id, &apps[0], AppQuicOptions::default(), &client_bin, None)
        .unwrap();
    let d2 = manager
        .install_app(&device.id, &apps[1], AppQuicOptions::default(), &client_bin, None)
        .unwrap();
    assert!(d1.exists() && d2.exists());

    // Save old client credentials before re-issuing certificates
    let old_client_cert = dir.path().join("old-client-cert.pem");
    let old_client_key = dir.path().join("old-client-key.pem");
    std::fs::copy(device.client_cert_path(), &old_client_cert).unwrap();
    std::fs::copy(device.client_key_path(), &old_client_key).unwrap();

    // 2. Re-issue certificates on both client and server
    let updated_dev = manager
        .reissue_certificates(&device.id, &auth, &client_bin)
        .unwrap();
    let pid_after: u32 = std::fs::read_to_string(remote_dev_dir.join("server.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_ne!(pid_before, pid_after, "server must restart with new certificates");

    // Old client certificate must be rejected by the restarted server
    let old_res = fetch_remote_apps(
        updated_dev.connect_addr().unwrap(),
        &updated_dev.server_name,
        &old_client_cert,
        &old_client_key,
        &updated_dev.server_ca_path(),
    )
    .await;
    assert!(
        old_res.is_err(),
        "old client certificate must be rejected after re-issuance"
    );

    // New client certificate must succeed
    let apps_after = fetch_remote_apps(
        updated_dev.connect_addr().unwrap(),
        &updated_dev.server_name,
        &updated_dev.client_cert_path(),
        &updated_dev.client_key_path(),
        &updated_dev.server_ca_path(),
    )
    .await
    .unwrap();
    assert_eq!(apps_after.len(), 2);

    // 3. Delete device: remote returns to pre-auth state, all apps uninstalled, local certs removed
    manager
        .remove_device(&updated_dev.id, Some(&auth), false)
        .unwrap();
    assert!(manager.devices().is_empty());
    assert!(!d1.exists(), "device app 1 .desktop must be uninstalled");
    assert!(!d2.exists(), "device app 2 .desktop must be uninstalled");
    assert!(!updated_dev.cert_dir.exists(), "local cert dir must be removed");
    assert!(!remote_dev_dir.exists(), "remote server dir must be removed");

    // Verify extra SAN helper directly too
    let san_dir = dir.path().join("san-check");
    let san_certs = generate_keypair_files_with_sans(
        &san_dir,
        "custom-srv",
        &["10.20.30.40".to_string(), "remote.example.internal".to_string()],
    )
    .unwrap();
    assert!(san_certs.server_cert.exists());
}

#[tokio::test]
async fn test_xwayland_server_error_when_missing_and_xwls_flag_when_present() {
    let _guard = test_env_lock().lock().await;
    let dir = TempDirGuard::new("qwp-xwls");
    let certs = generate_keypair_files(dir.path(), "quic-waypipe-server").unwrap();
    let comp_sock = dir.path().join("dummy-wayland-0");
    let _comp_listener = UnixListener::bind(&comp_sock).unwrap();

    // Case A: xwayland-satellite missing -> server returns clear ControlMsg::Error
    let _env_missing = EnvRestoreGuard::set("QWP_XWAYLAND_SATELLITE_BIN", "");
    let (ready_tx_a, ready_rx_a) = oneshot::channel::<SocketAddr>();
    let srv_opts_a = ServerOpts {
        listen: "127.0.0.1:0".parse().unwrap(),
        cert: certs.server_cert.clone(),
        key: certs.server_key.clone(),
        client_ca: certs.client_cert.clone(),
        waypipe_bin: PathBuf::from("waypipe"),
        socket_dir: dir.path().to_path_buf(),
    };
    let srv_task_a = tokio::spawn(async move {
        let _ = run_server_with_ready(srv_opts_a, Some(ready_tx_a)).await;
    });
    let addr_a = ready_rx_a.await.unwrap();

    let cli_opts_a = ClientOpts {
        connect: addr_a,
        server_name: "quic-waypipe-server".to_string(),
        cert: certs.client_cert.clone(),
        key: certs.client_key.clone(),
        server_ca: certs.server_cert.clone(),
        waypipe_bin: PathBuf::from("waypipe"),
        socket_dir: dir.path().to_path_buf(),
        profile: None,
        compress: Some("lz4".to_string()),
        no_gpu: true,
        video: None,
        threads: None,
        display: None,
        single_stream: false,
        bulk_threshold_kb: Some(256),
        audio: AudioMode::None,
        audio_mic: false,
        audio_bitrate_kbps: Some(96),
        xwayland: true,
        congestion: None,
        waypipe_debug: false,
        command: vec!["xeyes".to_string()],
        local_wayland_display: Some(comp_sock.to_string_lossy().into_owned()),
        local_pulse_server: None,
        local_pulse_cookie: None,
        diagnostics_ctx: None,
        force_reconfigure: false,
        confirm_dialog_bin_override: None,
    };

    let err = tokio::time::timeout(Duration::from_secs(10), run_client(cli_opts_a))
        .await
        .expect("Case A timed out")
        .expect_err("expected missing xwayland-satellite server error");
    let err_msg = format!("{err:#}");
    assert!(
        err_msg.contains("xwayland-satellite is not installed on the remote host"),
        "expected descriptive xwayland-satellite error, got: {err_msg}"
    );
    srv_task_a.abort();
    drop(_env_missing);

    // Case B: xwayland-satellite present -> server passes `--xwls` to waypipe
    let fake_xwls = dir.path().join("fake-xwayland-satellite");
    make_executable_script(&fake_xwls, "#!/bin/sh\nexit 0\n");
    let _env_present = EnvRestoreGuard::set(
        "QWP_XWAYLAND_SATELLITE_BIN",
        &fake_xwls.to_string_lossy(),
    );

    let waypipe_args_log = dir.path().join("waypipe-args.log");
    let fake_waypipe = dir.path().join("fake-waypipe.sh");
    make_executable_script(
        &fake_waypipe,
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" > \"{}\"\nexit 0\n",
            waypipe_args_log.display()
        ),
    );

    let (ready_tx_b, ready_rx_b) = oneshot::channel::<SocketAddr>();
    let srv_opts_b = ServerOpts {
        listen: "127.0.0.1:0".parse().unwrap(),
        cert: certs.server_cert.clone(),
        key: certs.server_key.clone(),
        client_ca: certs.client_cert.clone(),
        waypipe_bin: fake_waypipe,
        socket_dir: dir.path().to_path_buf(),
    };
    let srv_task_b = tokio::spawn(async move {
        let _ = run_server_with_ready(srv_opts_b, Some(ready_tx_b)).await;
    });
    let addr_b = ready_rx_b.await.unwrap();

    let cli_opts_b = ClientOpts {
        connect: addr_b,
        server_name: "quic-waypipe-server".to_string(),
        cert: certs.client_cert,
        key: certs.client_key,
        server_ca: certs.server_cert,
        waypipe_bin: PathBuf::from("waypipe"),
        socket_dir: dir.path().to_path_buf(),
        profile: None,
        compress: Some("lz4".to_string()),
        no_gpu: true,
        video: None,
        threads: None,
        display: None,
        single_stream: false,
        bulk_threshold_kb: Some(256),
        audio: AudioMode::None,
        audio_mic: false,
        audio_bitrate_kbps: Some(96),
        xwayland: true,
        congestion: None,
        waypipe_debug: false,
        command: vec!["glxgears".to_string()],
        local_wayland_display: Some(comp_sock.to_string_lossy().into_owned()),
        local_pulse_server: None,
        local_pulse_cookie: None,
        diagnostics_ctx: None,
        force_reconfigure: false,
        confirm_dialog_bin_override: None,
    };

    let code = tokio::time::timeout(Duration::from_secs(10), run_client(cli_opts_b))
        .await
        .expect("Case B timed out")
        .expect("Case B client failed");
    assert_eq!(code, 0);

    let logged_args = std::fs::read_to_string(&waypipe_args_log).unwrap();
    assert!(
        logged_args.contains("--xwls"),
        "expected `--xwls` passed to waypipe server, got: {logged_args}"
    );
    srv_task_b.abort();
}

#[tokio::test]
async fn test_remote_desktop_list_install_update_options_and_uninstall() {
    let _guard = test_env_lock().lock().await;
    let dir = TempDirGuard::new("qwp-desktop-mgr");
    let certs = generate_keypair_files(dir.path(), "quic-waypipe-server").unwrap();

    let remote_apps_dir = dir.path().join("remote-apps");
    std::fs::create_dir_all(&remote_apps_dir).unwrap();
    std::fs::write(
        remote_apps_dir.join("firefox.desktop"),
        "[Desktop Entry]\nType=Application\nName=Firefox\nName[ja]=Firefox 日本語\nExec=/usr/bin/firefox --new-window %U\nIcon=firefox\nCategories=Network;WebBrowser;\n",
    )
    .unwrap();
    std::fs::write(
        remote_apps_dir.join("xterm.desktop"),
        "[Desktop Entry]\nType=Application\nName=XTerm\nExec=xterm -title \"Remote XTerm\" %f\n",
    )
    .unwrap();
    std::fs::write(
        remote_apps_dir.join("hidden.desktop"),
        "[Desktop Entry]\nType=Application\nName=Hidden Tool\nNoDisplay=true\nExec=hidden-tool\n",
    )
    .unwrap();

    let _env_desktop = EnvRestoreGuard::set(
        "QWP_DESKTOP_DIRS",
        &remote_apps_dir.to_string_lossy(),
    );

    let (ready_tx, ready_rx) = oneshot::channel::<SocketAddr>();
    let srv_opts = ServerOpts {
        listen: "127.0.0.1:0".parse().unwrap(),
        cert: certs.server_cert.clone(),
        key: certs.server_key.clone(),
        client_ca: certs.client_cert.clone(),
        waypipe_bin: PathBuf::from("waypipe"),
        socket_dir: dir.path().to_path_buf(),
    };
    let srv_task = tokio::spawn(async move {
        let _ = run_server_with_ready(srv_opts, Some(ready_tx)).await;
    });
    let server_addr = ready_rx.await.unwrap();

    let apps = fetch_remote_apps(
        server_addr,
        "quic-waypipe-server",
        &certs.client_cert,
        &certs.client_key,
        &certs.server_cert,
    )
    .await
    .unwrap();
    srv_task.abort();

    assert_eq!(apps.len(), 2, "hidden.desktop must be excluded");
    let firefox = apps.iter().find(|a| a.id == "firefox.desktop").unwrap();
    assert_eq!(
        firefox.command_args,
        vec!["/usr/bin/firefox", "--new-window"]
    );
    let xterm = apps.iter().find(|a| a.id == "xterm.desktop").unwrap();
    assert_eq!(
        xterm.command_args,
        vec!["xterm", "-title", "Remote XTerm"]
    );

    // Provision a device record using mock ssh that copies certs without spawning a daemon
    let cfg_dir = dir.path().join("cfg");
    let apps_dir = dir.path().join("local-apps");
    let remote_cfg_dir = dir.path().join("remote-cfg");
    let mock_ssh = dir.path().join("mock-ssh-noop.sh");
    make_executable_script(
        &mock_ssh,
        &format!(
            "#!/bin/sh\nexport QWP_REMOTE_CONFIG_DIR=\"{}\"\ncat >/dev/null\nprintf '%s\\n' '{}'\n",
            remote_cfg_dir.display(),
            REMOTE_PROVISION_OK_MARKER
        ),
    );
    let mut manager = DeviceManager::load_or_init(cfg_dir.clone(), apps_dir.clone()).unwrap();
    let dev = manager
        .add_device(
            AddDeviceRequest {
                name: "Workstation".to_string(),
                host: "127.0.0.1".to_string(),
                quic_port: server_addr.port(),
                ssh_user: "oku".to_string(),
                ssh_port: 22,
                server_name: Some("quic-waypipe-server".to_string()),
                remote_bin: None,
            },
            &SshAuth {
                ssh_bin: mock_ssh,
                ..Default::default()
            },
        )
        .unwrap();

    let client_bin = PathBuf::from("/usr/local/bin/quic-waypipe-client");
    let opts_v1 = AppQuicOptions {
        compress: Some("lz4".to_string()),
        video: Some("h264,swenc".to_string()),
        no_gpu: true,
        threads: Some(2),
        xwayland: false,
        audio: AudioMode::Opus,
        audio_mic: true,
        audio_bitrate_kbps: Some(64),
    };
    let desktop_path = manager
        .install_app(&dev.id, firefox, opts_v1, &client_bin, None)
        .unwrap();
    assert!(desktop_path.exists());
    let content_v1 = std::fs::read_to_string(&desktop_path).unwrap();
    assert!(content_v1.contains(&format!(
        "Exec=/usr/local/bin/quic-waypipe-client --device {}",
        dev.id
    )));
    assert!(!content_v1.contains("quic-waypipe-client client"));
    assert!(content_v1.contains("--config-dir"));
    assert!(content_v1.contains("--compress lz4"));
    assert!(content_v1.contains("--video h264,swenc"));
    assert!(content_v1.contains("--no-gpu"));
    assert!(content_v1.contains("--threads 2"));
    assert!(content_v1.contains("--no-xwayland"));
    assert!(content_v1.contains("--audio opus"));
    assert!(content_v1.contains("--audio-mic"));
    assert!(content_v1.contains("--audio-bitrate-kbps 64"));
    assert!(!content_v1.contains("--auto-adapt"));
    assert!(!content_v1.contains("--no-auto-adapt"));
    assert!(!content_v1.contains("--bulk-threshold-kb"));
    assert!(!content_v1.contains("--cert"));
    assert!(!content_v1.contains("--server-ca"));
    assert!(!content_v1.contains("--profile"));
    assert!(!content_v1.contains("--single-stream"));
    assert!(content_v1.contains(&format!("X-QuicWaypipe-DeviceId={}", dev.id)));

    // Update per-app options to explicit concrete values
    let opts_v2 = AppQuicOptions {
        compress: None,
        video: None,
        no_gpu: false,
        threads: None,
        xwayland: true,
        audio: AudioMode::None,
        audio_mic: false,
        audio_bitrate_kbps: None,
    };
    let updated_path = manager
        .install_app(&dev.id, firefox, opts_v2.clone(), &client_bin, None)
        .unwrap();
    assert_eq!(updated_path, desktop_path);
    let content_v2 = std::fs::read_to_string(&updated_path).unwrap();
    assert!(content_v2.contains("--gpu"));
    assert!(content_v2.contains("--xwayland"));
    assert!(content_v2.contains("--audio none"));
    assert!(!content_v2.contains("--audio-mic"));
    assert!(!content_v2.contains("--no-audio-mic"));
    assert!(!content_v2.contains("--compress"));
    assert!(!content_v2.contains("--video"));
    assert!(!content_v2.contains("--threads"));
    assert!(!content_v2.contains("--no-xwayland"));
    assert!(!content_v2.contains("--audio-bitrate-kbps"));
    assert_eq!(
        manager
            .get_device(&dev.id)
            .unwrap()
            .installed_apps
            .get(&firefox.id)
            .unwrap()
            .options,
        opts_v2
    );

    // Uninstall single app
    manager.uninstall_app(&dev.id, &firefox.id).unwrap();
    assert!(!desktop_path.exists());
    assert!(manager
        .get_device(&dev.id)
        .unwrap()
        .installed_apps
        .is_empty());
}

#[tokio::test]
async fn test_device_based_cli_resolution_and_device_options_split() {
    let dir = TempDirGuard::new("qwp-cli-device");
    let cfg_dir = dir.path().join("local-config");
    let apps_dir = dir.path().join("local-apps");
    let remote_cfg_dir = dir.path().join("remote-config");
    let remote_desktop_dir = dir.path().join("remote-desktop");
    std::fs::create_dir_all(&remote_cfg_dir).unwrap();
    std::fs::create_dir_all(&remote_desktop_dir).unwrap();
    let _pid_guard = RemotePidCleanup(remote_cfg_dir.clone());

    std::fs::write(
        remote_desktop_dir.join("term.desktop"),
        "[Desktop Entry]\nType=Application\nName=Terminal\nExec=xterm\n",
    )
    .unwrap();

    let mock_ssh = dir.path().join("mock-ssh.sh");
    build_mock_ssh_script(&mock_ssh, &remote_cfg_dir, &remote_desktop_dir, None, None);

    let quic_port = find_free_udp_port();
    let qwp_srv_bin = PathBuf::from(env!("CARGO_BIN_EXE_quic-waypipe-server"));
    let client_bin = PathBuf::from("/usr/local/bin/quic-waypipe-client");
    let mut manager = DeviceManager::load_or_init(cfg_dir.clone(), apps_dir.clone()).unwrap();
    let auth = SshAuth {
        password: None,
        ssh_bin: mock_ssh,
        strict_host_key_checking: false,
    };

    let device = manager
        .add_device(
            AddDeviceRequest {
                name: "Dev Server".to_string(),
                host: "127.0.0.1".to_string(),
                quic_port,
                ssh_user: "tester".to_string(),
                ssh_port: 22,
                server_name: None,
                remote_bin: Some(qwp_srv_bin.to_string_lossy().into_owned()),
            },
            &auth,
        )
        .unwrap();

    // Update per-device QUIC & App Default options
    let custom_dev_opts = DeviceQuicOptions {
        profile: Some(ProfilePreset::Slow),
        bulk_threshold_kb: Some(128),
        single_stream: true,
        compress: Some("zstd=5".to_string()),
        video: Some("av1,bpf=60000".to_string()),
        no_gpu: true,
        threads: Some(2),
        xwayland: false,
        audio: AudioMode::Opus,
        audio_mic: true,
        audio_bitrate_kbps: Some(64),
    };
    let updated_dev = manager
        .update_device_options(&device.id, custom_dev_opts.clone(), &client_bin)
        .unwrap();
    assert_eq!(updated_dev.quic_options, custom_dev_opts);

    // Reload from disk and verify persistence + lookup by ID and display name
    let found_by_id = find_client_device(&cfg_dir, &device.id).unwrap();
    let found_by_name = find_client_device(&cfg_dir, "Dev Server").unwrap();
    assert_eq!(found_by_id.id, found_by_name.id);
    assert_eq!(found_by_id.quic_options, custom_dev_opts);

    // Verify server cert path resolution directly under config_dir/server/
    let (s_cert, s_key, c_cert) = resolve_server_cert_paths(&remote_cfg_dir).unwrap();
    assert!(s_cert.exists() && s_key.exists() && c_cert.exists());

    // Verify legacy server/<device>/ layout is NOT read automatically (no legacy fallback)
    let legacy_root = dir.path().join("legacy-only-config");
    let legacy_dev_dir = legacy_root.join("server").join("oldhost");
    std::fs::create_dir_all(&legacy_dev_dir).unwrap();
    std::fs::copy(&s_cert, legacy_dev_dir.join("server-cert.pem")).unwrap();
    std::fs::copy(&s_key, legacy_dev_dir.join("server-key.pem")).unwrap();
    std::fs::copy(&c_cert, legacy_dev_dir.join("client-cert.pem")).unwrap();
    assert!(
        resolve_server_cert_paths(&legacy_root).is_err(),
        "legacy server/<device>/ directory must not be resolved without flat server/ certs"
    );

    // Verify CLI client parsing & merging with DeviceQuicOptions (without --cert/--key/--server-ca)
    let client_args = ClientCli::try_parse_from([
        "quic-waypipe-client",
        "--device",
        "Dev Server",
        "--config-dir",
        cfg_dir.to_str().unwrap(),
        "--",
        "xterm",
    ])
    .unwrap();
    let resolved_client = resolve_client_opts(client_args).unwrap();
    assert_eq!(resolved_client.connect.port(), quic_port);
    assert_eq!(resolved_client.server_name, updated_dev.server_name);
    assert_eq!(resolved_client.cert, updated_dev.client_cert_path());
    assert_eq!(resolved_client.key, updated_dev.client_key_path());
    assert_eq!(resolved_client.server_ca, updated_dev.server_ca_path());
    assert_eq!(resolved_client.profile, Some(ProfilePreset::Slow));
    assert_eq!(resolved_client.bulk_threshold_kb, Some(128));
    assert_eq!(resolved_client.compress.as_deref(), Some("zstd=5"));
    assert_eq!(resolved_client.video.as_deref(), Some("av1,bpf=60000"));
    assert!(resolved_client.no_gpu);
    assert_eq!(resolved_client.threads, Some(2));
    assert!(!resolved_client.xwayland);
    assert!(resolved_client.single_stream);
    assert_eq!(resolved_client.audio, AudioMode::Opus);
    assert!(resolved_client.audio_mic);
    assert_eq!(resolved_client.audio_bitrate_kbps, Some(64));

    // Verify CLI negative/positive flags override DeviceQuicOptions
    let override_args = ClientCli::try_parse_from([
        "quic-waypipe-client",
        "--device",
        &device.id,
        "--config-dir",
        cfg_dir.to_str().unwrap(),
        "--profile",
        "lan",
        "--bulk-threshold-kb",
        "512",
        "--compress",
        "lz4",
        "--gpu",
        "--multi-stream",
        "--xwayland",
        "--audio",
        "none",
        "--no-audio-mic",
        "--audio-bitrate-kbps",
        "32",
        "--threads",
        "4",
        "--",
        "xterm",
    ])
    .unwrap();
    let resolved_override = resolve_client_opts(override_args).unwrap();
    assert_eq!(resolved_override.profile, Some(ProfilePreset::Lan));
    assert_eq!(resolved_override.bulk_threshold_kb, Some(512));
    assert_eq!(resolved_override.compress.as_deref(), Some("lz4"));
    assert!(!resolved_override.no_gpu);
    assert!(!resolved_override.single_stream);
    assert!(resolved_override.xwayland);
    assert_eq!(resolved_override.audio, AudioMode::None);
    assert!(!resolved_override.audio_mic);
    assert_eq!(resolved_override.audio_bitrate_kbps, Some(32));
    assert_eq!(resolved_override.threads, Some(4));

    // Verify removed `--device` flag is rejected and missing cert dir fails fast
    let srv_rejected_dev = std::process::Command::new(&qwp_srv_bin)
        .args(["--device", "foo", "--listen", "127.0.0.1:0"])
        .output()
        .unwrap();
    assert!(!srv_rejected_dev.status.success());
    assert!(
        ServerCli::try_parse_from(["quic-waypipe-server", "--profile", "wan"]).is_err(),
        "removed server --profile flag must be rejected"
    );
    assert!(
        ServerCli::try_parse_from(["quic-waypipe-server", "--congestion", "cubic"]).is_err(),
        "removed server --congestion flag must be rejected"
    );

    let empty_srv_cfg = dir.path().join("empty-srv-cfg");
    std::fs::create_dir_all(&empty_srv_cfg).unwrap();
    let srv_missing_certs = std::process::Command::new(&qwp_srv_bin)
        .args([
            "--config-dir",
            empty_srv_cfg.to_str().unwrap(),
            "--listen",
            "127.0.0.1:0",
        ])
        .output()
        .unwrap();
    assert!(!srv_missing_certs.status.success());
    let missing_stderr = String::from_utf8_lossy(&srv_missing_certs.stderr);
    assert!(
        missing_stderr.contains("server certificate directory not found"),
        "expected missing certificate dir diagnostic, got: {missing_stderr}"
    );

    // Stop provisioned server and start real `quic-waypipe-server` directly without `--device` or cert args
    let pid_file = remote_cfg_dir.join("server").join("server.pid");
    let pid: u32 = std::fs::read_to_string(&pid_file).unwrap().trim().parse().unwrap();
    let _ = std::process::Command::new("kill").arg(pid.to_string()).status();
    tokio::time::sleep(Duration::from_millis(250)).await;

    let srv_args = ServerCli::try_parse_from([
        "quic-waypipe-server",
        "--config-dir",
        remote_cfg_dir.to_str().unwrap(),
        "--listen",
        &format!("127.0.0.1:{quic_port}"),
    ])
    .unwrap();
    let resolved_srv = resolve_server_opts(srv_args).unwrap();
    assert_eq!(resolved_srv.cert, s_cert);
    assert_eq!(resolved_srv.key, s_key);
    assert_eq!(resolved_srv.client_ca, c_cert);

    let child = std::process::Command::new(&qwp_srv_bin)
        .env("QWP_DESKTOP_DIRS", &remote_desktop_dir)
        .args([
            "--config-dir",
            remote_cfg_dir.to_str().unwrap(),
            "--listen",
            &format!("127.0.0.1:{quic_port}"),
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let _child_guard = ChildGuard::new(child);
    tokio::time::sleep(Duration::from_millis(300)).await;

    let apps = fetch_remote_apps(
        resolved_client.connect,
        &resolved_client.server_name,
        &resolved_client.cert,
        &resolved_client.key,
        &resolved_client.server_ca,
    )
    .await
    .unwrap();
    assert_eq!(apps.len(), 1);
    assert_eq!(apps[0].id, "term.desktop");
}

#[tokio::test]
async fn test_cert_reissue_consistency_and_running_manual_stopped_server_states() {
    let dir = TempDirGuard::new("qwp-reissue-states");
    let cfg_dir = dir.path().join("local-config");
    let apps_dir = dir.path().join("local-apps");
    let remote_cfg_dir = dir.path().join("remote-config");
    let remote_desktop_dir = dir.path().join("remote-desktop");
    std::fs::create_dir_all(&remote_cfg_dir).unwrap();
    std::fs::create_dir_all(&remote_desktop_dir).unwrap();
    let _pid_guard = RemotePidCleanup(remote_cfg_dir.clone());

    std::fs::write(
        remote_desktop_dir.join("app.desktop"),
        "[Desktop Entry]\nType=Application\nName=Test App\nExec=/usr/bin/true\n",
    )
    .unwrap();

    let mock_ssh = dir.path().join("mock-ssh.sh");
    build_mock_ssh_script(&mock_ssh, &remote_cfg_dir, &remote_desktop_dir, None, None);

    let quic_port = find_free_udp_port();
    let qwp_srv_bin = PathBuf::from(env!("CARGO_BIN_EXE_quic-waypipe-server"));
    let client_bin = PathBuf::from("/usr/local/bin/quic-waypipe-client");
    let mut manager = DeviceManager::load_or_init(cfg_dir.clone(), apps_dir.clone()).unwrap();
    let auth = SshAuth {
        password: None,
        ssh_bin: mock_ssh,
        strict_host_key_checking: false,
    };

    let dev = manager
        .add_device(
            AddDeviceRequest {
                name: "State Host".to_string(),
                host: "127.0.0.1".to_string(),
                quic_port,
                ssh_user: "tester".to_string(),
                ssh_port: 22,
                server_name: None,
                remote_bin: Some(qwp_srv_bin.to_string_lossy().into_owned()),
            },
            &auth,
        )
        .unwrap();
    let remote_dev_dir = remote_cfg_dir.join("server");

    // 1. Stopped state: kill server & remove server.pid, then reissue -> succeeds & restarts server
    let pid1: u32 = std::fs::read_to_string(remote_dev_dir.join("server.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let _ = std::process::Command::new("kill").arg("-9").arg(pid1.to_string()).status();
    let _ = std::fs::remove_file(remote_dev_dir.join("server.pid"));
    tokio::time::sleep(Duration::from_millis(150)).await;

    let stopped_probe = tokio::time::timeout(
        Duration::from_secs(2),
        fetch_remote_apps(
            dev.connect_addr().unwrap(),
            &dev.server_name,
            &dev.client_cert_path(),
            &dev.client_key_path(),
            &dev.server_ca_path(),
        ),
    )
    .await;
    assert!(
        !matches!(stopped_probe, Ok(Ok(_))),
        "stopped server must not accept connection"
    );

    let dev_after_stopped = manager
        .reissue_certificates(&dev.id, &auth, &client_bin)
        .unwrap();
    let apps = fetch_remote_apps(
        dev_after_stopped.connect_addr().unwrap(),
        &dev_after_stopped.server_name,
        &dev_after_stopped.client_cert_path(),
        &dev_after_stopped.client_key_path(),
        &dev_after_stopped.server_ca_path(),
    )
    .await
    .unwrap();
    assert_eq!(apps.len(), 1);

    // 2. Manual running state (no server.pid file): stop managed server, delete server.pid,
    // spawn manual `quic-waypipe-server`, then reissue -> stops manual server and succeeds
    let pid2: u32 = std::fs::read_to_string(remote_dev_dir.join("server.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let _ = std::process::Command::new("kill").arg(pid2.to_string()).status();
    let _ = std::fs::remove_file(remote_dev_dir.join("server.pid"));
    tokio::time::sleep(Duration::from_millis(250)).await;

    let manual_child = std::process::Command::new(&qwp_srv_bin)
        .env("QWP_DESKTOP_DIRS", &remote_desktop_dir)
        .args([
            "--config-dir",
            remote_cfg_dir.to_str().unwrap(),
            "--listen",
            &format!("0.0.0.0:{quic_port}"),
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let mut manual_guard = ChildGuard::new(manual_child);
    tokio::time::sleep(Duration::from_millis(300)).await;

    let dev_after_manual = manager
        .reissue_certificates(&dev.id, &auth, &client_bin)
        .unwrap();
    // Manual child must have been stopped by reissue
    let manual_exited = manual_guard.0.as_mut().unwrap().try_wait().unwrap().is_some();
    assert!(manual_exited, "manual quic-waypipe-server must be stopped on reissue");

    let apps2 = fetch_remote_apps(
        dev_after_manual.connect_addr().unwrap(),
        &dev_after_manual.server_name,
        &dev_after_manual.client_cert_path(),
        &dev_after_manual.client_key_path(),
        &dev_after_manual.server_ca_path(),
    )
    .await
    .unwrap();
    assert_eq!(apps2.len(), 1);

    // 3a. Server failure while running (bad remote_bin): neither server nor client certs change,
    // and existing connection continues to work
    let srv_scert_before = std::fs::read(remote_dev_dir.join("server-cert.pem")).unwrap();
    let srv_skey_before = std::fs::read(remote_dev_dir.join("server-key.pem")).unwrap();
    let srv_ccert_before = std::fs::read(remote_dev_dir.join("client-cert.pem")).unwrap();
    let cli_scert_before = std::fs::read(dev_after_manual.server_ca_path()).unwrap();
    let cli_ccert_before = std::fs::read(dev_after_manual.client_cert_path()).unwrap();
    let cli_ckey_before = std::fs::read(dev_after_manual.client_key_path()).unwrap();

    manager.get_device_mut(&dev.id).unwrap().remote_bin =
        "/nonexistent/missing-quic-waypipe-server".to_string();
    let err_missing_bin = manager
        .reissue_certificates(&dev.id, &auth, &client_bin)
        .expect_err("reissue must fail when remote_bin is missing");
    assert!(format!("{err_missing_bin:#}").contains("missing-quic-waypipe-server"));

    assert_eq!(std::fs::read(remote_dev_dir.join("server-cert.pem")).unwrap(), srv_scert_before);
    assert_eq!(std::fs::read(remote_dev_dir.join("server-key.pem")).unwrap(), srv_skey_before);
    assert_eq!(std::fs::read(remote_dev_dir.join("client-cert.pem")).unwrap(), srv_ccert_before);
    assert_eq!(std::fs::read(dev_after_manual.server_ca_path()).unwrap(), cli_scert_before);
    assert_eq!(std::fs::read(dev_after_manual.client_cert_path()).unwrap(), cli_ccert_before);
    assert_eq!(std::fs::read(dev_after_manual.client_key_path()).unwrap(), cli_ckey_before);

    // Existing running server still accepts old client cert
    assert_eq!(
        fetch_remote_apps(
            dev_after_manual.connect_addr().unwrap(),
            &dev_after_manual.server_name,
            &dev_after_manual.client_cert_path(),
            &dev_after_manual.client_key_path(),
            &dev_after_manual.server_ca_path(),
        )
        .await
        .unwrap()
        .len(),
        1
    );

    // 3b. Server failure after swap (port occupied by unrelated process / failing server):
    // server rolls back old certs AND client does NOT update certs
    let pid3: u32 = std::fs::read_to_string(remote_dev_dir.join("server.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let _ = std::process::Command::new("kill").arg(pid3.to_string()).status();
    let _ = std::fs::remove_file(remote_dev_dir.join("server.pid"));
    tokio::time::sleep(Duration::from_millis(250)).await;

    let blocker_socket = std::net::UdpSocket::bind(format!("0.0.0.0:{quic_port}")).unwrap();
    manager.get_device_mut(&dev.id).unwrap().remote_bin = qwp_srv_bin.to_string_lossy().into_owned();
    let err_port_busy = manager
        .reissue_certificates(&dev.id, &auth, &client_bin)
        .expect_err("reissue must fail when port is held by unrelated process");
    drop(blocker_socket);
    assert!(
        !format!("{err_port_busy:#}").is_empty(),
        "expected startup failure diagnostic"
    );

    assert_eq!(std::fs::read(remote_dev_dir.join("server-cert.pem")).unwrap(), srv_scert_before);
    assert_eq!(std::fs::read(remote_dev_dir.join("server-key.pem")).unwrap(), srv_skey_before);
    assert_eq!(std::fs::read(remote_dev_dir.join("client-cert.pem")).unwrap(), srv_ccert_before);
    assert_eq!(std::fs::read(dev_after_manual.server_ca_path()).unwrap(), cli_scert_before);
    assert_eq!(std::fs::read(dev_after_manual.client_cert_path()).unwrap(), cli_ccert_before);
    assert_eq!(std::fs::read(dev_after_manual.client_key_path()).unwrap(), cli_ckey_before);
}

#[tokio::test]
async fn test_ssh_start_remote_server() {
    let dir = TempDirGuard::new("qwp-ssh-start");
    let cfg_dir = dir.path().join("local-config");
    let apps_dir = dir.path().join("local-apps");
    let remote_cfg_dir = dir.path().join("remote-config");
    let remote_desktop_dir = dir.path().join("remote-desktop");
    std::fs::create_dir_all(&remote_cfg_dir).unwrap();
    std::fs::create_dir_all(&remote_desktop_dir).unwrap();
    let _pid_guard = RemotePidCleanup(remote_cfg_dir.clone());

    std::fs::write(
        remote_desktop_dir.join("hello.desktop"),
        "[Desktop Entry]\nType=Application\nName=Hello\nExec=/usr/bin/true\n",
    )
    .unwrap();

    let mock_ssh = dir.path().join("mock-ssh.sh");
    build_mock_ssh_script(&mock_ssh, &remote_cfg_dir, &remote_desktop_dir, None, None);

    let quic_port = find_free_udp_port();
    let qwp_srv_bin = PathBuf::from(env!("CARGO_BIN_EXE_quic-waypipe-server"));
    let mut manager = DeviceManager::load_or_init(cfg_dir, apps_dir).unwrap();
    let auth = SshAuth {
        password: None,
        ssh_bin: mock_ssh,
        strict_host_key_checking: false,
    };

    let dev = manager
        .add_device(
            AddDeviceRequest {
                name: "Start Host".to_string(),
                host: "127.0.0.1".to_string(),
                quic_port,
                ssh_user: "tester".to_string(),
                ssh_port: 22,
                server_name: None,
                remote_bin: Some(qwp_srv_bin.to_string_lossy().into_owned()),
            },
            &auth,
        )
        .unwrap();
    let pid_file = remote_cfg_dir.join("server").join("server.pid");
    let pid1: u32 = std::fs::read_to_string(&pid_file).unwrap().trim().parse().unwrap();

    // Stop server externally, confirm connection fails, then start via SSH
    let _ = std::process::Command::new("kill").arg("-9").arg(pid1.to_string()).status();
    let _ = std::fs::remove_file(&pid_file);
    tokio::time::sleep(Duration::from_millis(150)).await;

    let stopped_probe = tokio::time::timeout(
        Duration::from_secs(2),
        fetch_remote_apps(
            dev.connect_addr().unwrap(),
            &dev.server_name,
            &dev.client_cert_path(),
            &dev.client_key_path(),
            &dev.server_ca_path(),
        ),
    )
    .await;
    assert!(
        !matches!(stopped_probe, Ok(Ok(_))),
        "stopped server must not accept connection"
    );

    manager.start_remote_server(&dev.id, &auth).unwrap();
    let pid2: u32 = std::fs::read_to_string(&pid_file).unwrap().trim().parse().unwrap();
    assert_ne!(pid1, pid2);
    assert_eq!(
        fetch_remote_apps(
            dev.connect_addr().unwrap(),
            &dev.server_name,
            &dev.client_cert_path(),
            &dev.client_key_path(),
            &dev.server_ca_path(),
        )
        .await
        .unwrap()
        .len(),
        1
    );

    // Calling start_remote_server while already running cleanly restarts it
    manager.start_remote_server(&dev.id, &auth).unwrap();
    let pid3: u32 = std::fs::read_to_string(&pid_file).unwrap().trim().parse().unwrap();
    assert_ne!(pid2, pid3);
    assert_eq!(
        fetch_remote_apps(
            dev.connect_addr().unwrap(),
            &dev.server_name,
            &dev.client_cert_path(),
            &dev.client_key_path(),
            &dev.server_ca_path(),
        )
        .await
        .unwrap()
        .len(),
        1
    );
}

#[tokio::test]
async fn test_remote_app_icon_fetch_install_preserve_and_cleanup() {
    let _guard = test_env_lock().lock().await;
    let dir = TempDirGuard::new("qwp-icons");
    let cfg_dir = dir.path().join("local-config");
    let data_home = dir.path().join("local-share");
    let apps_dir = data_home.join("applications");
    let remote_cfg_dir = dir.path().join("remote-config");
    let remote_desktop_dir = dir.path().join("remote-desktop");
    let remote_icon_dir = dir.path().join("remote-icons");
    std::fs::create_dir_all(&remote_cfg_dir).unwrap();
    std::fs::create_dir_all(&remote_desktop_dir).unwrap();
    std::fs::create_dir_all(remote_icon_dir.join("hicolor/scalable/apps")).unwrap();
    std::fs::create_dir_all(remote_icon_dir.join("hicolor/128x128/apps")).unwrap();
    let _pid_guard = RemotePidCleanup(remote_cfg_dir.clone());

    let svg_bytes = b"<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"64\" height=\"64\"></svg>";
    let png_bytes = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDRfake-png-bytes";
    std::fs::write(
        remote_icon_dir.join("hicolor/scalable/apps/firefox.svg"),
        svg_bytes,
    )
    .unwrap();
    std::fs::write(
        remote_icon_dir.join("hicolor/128x128/apps/firefox.png"),
        png_bytes,
    )
    .unwrap();

    let abs_icon_path = dir.path().join("custom-tool.png");
    std::fs::write(&abs_icon_path, png_bytes).unwrap();

    std::fs::write(
        remote_desktop_dir.join("firefox.desktop"),
        "[Desktop Entry]\nType=Application\nName=Firefox\nExec=firefox\nIcon=firefox\n",
    )
    .unwrap();
    std::fs::write(
        remote_desktop_dir.join("custom.desktop"),
        format!(
            "[Desktop Entry]\nType=Application\nName=Custom\nExec=custom-tool\nIcon={}\n",
            abs_icon_path.display()
        ),
    )
    .unwrap();

    let _env_desk = EnvRestoreGuard::set("QWP_DESKTOP_DIRS", &remote_desktop_dir.to_string_lossy());
    let _env_icons = EnvRestoreGuard::set("QWP_ICON_DIRS", &remote_icon_dir.to_string_lossy());

    let mock_ssh = dir.path().join("mock-ssh.sh");
    build_mock_ssh_script(
        &mock_ssh,
        &remote_cfg_dir,
        &remote_desktop_dir,
        Some(&remote_icon_dir),
        None,
    );

    let quic_port = find_free_udp_port();
    let qwp_srv_bin = PathBuf::from(env!("CARGO_BIN_EXE_quic-waypipe-server"));
    let client_bin = PathBuf::from("/usr/local/bin/quic-waypipe-client");
    let mut manager = DeviceManager::load_or_init(cfg_dir, apps_dir.clone()).unwrap();
    let auth = SshAuth {
        password: None,
        ssh_bin: mock_ssh,
        strict_host_key_checking: false,
    };

    let dev = manager
        .add_device(
            AddDeviceRequest {
                name: "Icon Host".to_string(),
                host: "127.0.0.1".to_string(),
                quic_port,
                ssh_user: "tester".to_string(),
                ssh_port: 22,
                server_name: None,
                remote_bin: Some(qwp_srv_bin.to_string_lossy().into_owned()),
            },
            &auth,
        )
        .unwrap();

    let apps = fetch_remote_apps(
        dev.connect_addr().unwrap(),
        &dev.server_name,
        &dev.client_cert_path(),
        &dev.client_key_path(),
        &dev.server_ca_path(),
    )
    .await
    .unwrap();
    manager.set_cached_remote_apps(&dev.id, apps.clone()).unwrap();

    let firefox = apps.iter().find(|a| a.id == "firefox.desktop").unwrap();
    let custom = apps.iter().find(|a| a.id == "custom.desktop").unwrap();

    let fx_icon = fetch_remote_app_icon(
        dev.connect_addr().unwrap(),
        &dev.server_name,
        &dev.client_cert_path(),
        &dev.client_key_path(),
        &dev.server_ca_path(),
        &firefox.id,
    )
    .await
    .unwrap()
    .expect("expected SVG icon for firefox");
    assert_eq!(fx_icon.extension, "svg");
    assert_eq!(fx_icon.decode_bytes().unwrap(), svg_bytes);

    let custom_icon = fetch_remote_app_icon(
        dev.connect_addr().unwrap(),
        &dev.server_name,
        &dev.client_cert_path(),
        &dev.client_key_path(),
        &dev.server_ca_path(),
        &custom.id,
    )
    .await
    .unwrap()
    .expect("expected absolute PNG icon for custom");
    assert_eq!(custom_icon.extension, "png");
    assert_eq!(custom_icon.decode_bytes().unwrap(), png_bytes);

    let fx_desktop = manager
        .install_app(
            &dev.id,
            firefox,
            AppQuicOptions::default(),
            &client_bin,
            Some(&fx_icon),
        )
        .unwrap();
    let custom_desktop = manager
        .install_app(
            &dev.id,
            custom,
            AppQuicOptions::default(),
            &client_bin,
            Some(&custom_icon),
        )
        .unwrap();

    let icons_dir = local_icons_dir_for_applications_dir(&apps_dir);
    assert_eq!(icons_dir, data_home.join("icons").join("quic-waypipe"));
    let fx_local_icon = icons_dir.join(format!("quic-waypipe-{}-firefox.svg", dev.id));
    let custom_local_icon = icons_dir.join(format!("quic-waypipe-{}-custom.png", dev.id));
    assert_eq!(std::fs::read(&fx_local_icon).unwrap(), svg_bytes);
    assert_eq!(std::fs::read(&custom_local_icon).unwrap(), png_bytes);

    let fx_desktop_text = std::fs::read_to_string(&fx_desktop).unwrap();
    assert!(fx_desktop_text.contains(&format!("Icon={}", fx_local_icon.display())));
    assert!(fx_desktop_text.contains(&format!("--device {}", dev.id)));
    assert!(!fx_desktop_text.contains("--cert"));

    // Regenerating .desktop entries via update_device_options must preserve local Icon= path
    manager
        .update_device_options(&dev.id, DeviceQuicOptions::default(), &client_bin)
        .unwrap();
    let fx_desktop_text_after = std::fs::read_to_string(&fx_desktop).unwrap();
    assert!(fx_desktop_text_after.contains(&format!("Icon={}", fx_local_icon.display())));

    // Uninstall single app removes BOTH .desktop and its icon while keeping other apps intact
    manager.uninstall_app(&dev.id, &firefox.id).unwrap();
    assert!(!fx_desktop.exists());
    assert!(!fx_local_icon.exists());
    assert!(custom_desktop.exists());
    assert!(custom_local_icon.exists());

    // Remove device cleans up remaining .desktop and icon files
    manager.remove_device(&dev.id, Some(&auth), false).unwrap();
    assert!(!custom_desktop.exists());
    assert!(!custom_local_icon.exists());
}

#[tokio::test]
async fn test_phase2_strict_cross_lane_ordering_and_inject_rids_atomicity() {
    let dir = TempDirGuard::new("qwp-v2-order");
    let (_server_ep, _client_ep, server_conn, client_conn) = setup_quic_pair(&dir).await;

    // Part A: Strict FIFO ordering across mixed frame sizes & types on Ordered Core.
    {
        let (mut srv_uds_a, srv_uds_b) = UnixStream::pair().unwrap();
        let (cli_uds_a, mut cli_uds_b) = UnixStream::pair().unwrap();

        let mut srv_lanes: [Option<(quinn::SendStream, quinn::RecvStream)>; 2] = [None, None];
        for idx in 0u8..2u8 {
            let (mut s, r) = server_conn.open_bi().await.unwrap();
            s.write_all(&[idx]).await.unwrap();
            srv_lanes[idx as usize] = Some((s, r));
        }

        let mut cli_lanes: [Option<(quinn::SendStream, quinn::RecvStream)>; 2] = [None, None];
        for _ in 0..2 {
            let (cs, mut cr) = client_conn.accept_bi().await.unwrap();
            let mut tag = [0u8; 1];
            cr.read_exact(&mut tag).await.unwrap();
            cli_lanes[tag[0] as usize] = Some((cs, cr));
        }

        let srv_bridge = tokio::spawn(async move {
            bridge_uds_and_quic_v2(
                srv_uds_b,
                srv_lanes[0].take().unwrap(),
                srv_lanes[1].take().unwrap(),
                true,
            )
            .await
            .unwrap()
        });
        let cli_bridge = tokio::spawn(async move {
            bridge_uds_and_quic_v2(
                cli_uds_a,
                cli_lanes[0].take().unwrap(),
                cli_lanes[1].take().unwrap(),
                false,
            )
            .await
            .unwrap()
        });

        let init_hdr = [0x8c, 0x0a, 0x01, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let mut expected_pkts = Vec::new();
        for frame_idx in 0u8..5u8 {
            expected_pkts.push(make_packet(WmsgType::OpenFile, &[frame_idx, 1]));
            expected_pkts.push(make_packet(WmsgType::BufferFill, &vec![frame_idx.wrapping_add(0x10); 512 * 1024]));
            expected_pkts.push(make_packet(WmsgType::BufferDiff, &vec![frame_idx.wrapping_add(0x20); 4 * 1024]));
            expected_pkts.push(make_packet(WmsgType::BufferDiff, &vec![frame_idx.wrapping_add(0x30); 300 * 1024]));
            expected_pkts.push(make_packet(WmsgType::BufferDiff, &vec![frame_idx.wrapping_add(0x40); 4 * 1024]));
            expected_pkts.push(make_packet(WmsgType::SendDMAVidPacket, &vec![frame_idx.wrapping_add(0x50); 32 * 1024]));
            expected_pkts.push(make_packet(WmsgType::SignalTimeline, &[frame_idx, 2]));
            expected_pkts.push(make_packet(WmsgType::Protocol, format!("COMMIT_{frame_idx}").as_bytes()));
        }

        let pkts_to_send = expected_pkts.clone();
        let write_task = tokio::spawn(async move {
            srv_uds_a.write_all(&init_hdr).await.unwrap();
            for pkt in &pkts_to_send {
                srv_uds_a.write_all(pkt).await.unwrap();
            }
            srv_uds_a.shutdown().await.unwrap();
        });

        let mut got_init = [0u8; SERVER_INIT_HEADER_LEN];
        cli_uds_b.read_exact(&mut got_init).await.unwrap();
        assert_eq!(got_init, init_hdr);

        let mut got_pkts = Vec::new();
        while let Some((_hdr, pkt)) = read_wmsg_packet(&mut cli_uds_b).await.unwrap() {
            got_pkts.push(pkt.to_vec());
        }
        assert_eq!(got_pkts.len(), expected_pkts.len());
        for (idx, (got, exp)) in got_pkts.iter().zip(expected_pkts.iter()).enumerate() {
            assert_eq!(got, exp, "packet #{idx} arrived out of order across lanes");
        }

        cli_uds_b.shutdown().await.unwrap();
        drop(cli_uds_b);
        tokio::time::timeout(Duration::from_secs(5), write_task)
            .await
            .unwrap()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), srv_bridge)
            .await
            .unwrap()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), cli_bridge)
            .await
            .unwrap()
            .unwrap();
    }

    // Part B: InjectRIDs+Protocol atomicity, PipeTransfer concurrency, and PipeShutdownW/Close ordering.
    {
        let (mut srv_uds_a, srv_uds_b) = UnixStream::pair().unwrap();
        let (cli_uds_a, mut cli_uds_b) = UnixStream::pair().unwrap();

        let mut srv_lanes: [Option<(quinn::SendStream, quinn::RecvStream)>; 2] = [None, None];
        for idx in 0u8..2u8 {
            let (mut s, r) = server_conn.open_bi().await.unwrap();
            s.write_all(&[10 + idx]).await.unwrap();
            srv_lanes[idx as usize] = Some((s, r));
        }

        let mut cli_lanes: [Option<(quinn::SendStream, quinn::RecvStream)>; 2] = [None, None];
        for _ in 0..2 {
            let (cs, mut cr) = client_conn.accept_bi().await.unwrap();
            let mut tag = [0u8; 1];
            cr.read_exact(&mut tag).await.unwrap();
            cli_lanes[(tag[0] - 10) as usize] = Some((cs, cr));
        }

        let srv_bridge = tokio::spawn(async move {
            bridge_uds_and_quic_v2(
                srv_uds_b,
                srv_lanes[0].take().unwrap(),
                srv_lanes[1].take().unwrap(),
                true,
            )
            .await
            .unwrap()
        });
        let cli_bridge = tokio::spawn(async move {
            bridge_uds_and_quic_v2(
                cli_uds_a,
                cli_lanes[0].take().unwrap(),
                cli_lanes[1].take().unwrap(),
                false,
            )
            .await
            .unwrap()
        });

        let init_hdr = [0x8c, 0x0a, 0x01, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let pkt_open_pipe = make_packet(WmsgType::OpenIRPipe, b"PIPE_A");
        let pkt_pipe_1 = make_packet(WmsgType::PipeTransfer, &vec![0xA1; 512 * 1024]);
        let pkt_fast_input = make_packet(WmsgType::Protocol, b"FAST_INPUT");
        let pkt_inject = make_packet(WmsgType::InjectRIDs, b"RID_PAIR");
        let pkt_with_fd = make_packet(WmsgType::Protocol, b"PROTO_WITH_FD");
        let pkt_pipe_2 = make_packet(WmsgType::PipeTransfer, &vec![0xB2; 512 * 1024]);
        let pkt_pipe_shut = make_packet(WmsgType::PipeShutdownW, b"SHUT_A");
        let pkt_close = make_packet(WmsgType::Close, b"CLOSE_A");
        let pkt_open_file = make_packet(WmsgType::OpenFile, b"REUSE_RID");

        let write_task = tokio::spawn(async move {
            srv_uds_a.write_all(&init_hdr).await.unwrap();
            srv_uds_a.write_all(&pkt_open_pipe).await.unwrap();
            srv_uds_a.write_all(&pkt_pipe_1).await.unwrap();
            srv_uds_a.write_all(&pkt_fast_input).await.unwrap();
            srv_uds_a.write_all(&pkt_inject).await.unwrap();
            srv_uds_a.write_all(&pkt_with_fd).await.unwrap();
            srv_uds_a.write_all(&pkt_pipe_2).await.unwrap();
            srv_uds_a.write_all(&pkt_pipe_shut).await.unwrap();
            srv_uds_a.write_all(&pkt_close).await.unwrap();
            srv_uds_a.write_all(&pkt_open_file).await.unwrap();
            srv_uds_a.shutdown().await.unwrap();
        });

        let mut got_init = [0u8; SERVER_INIT_HEADER_LEN];
        cli_uds_b.read_exact(&mut got_init).await.unwrap();
        assert_eq!(got_init, init_hdr);

        let mut received = Vec::new();
        while let Some((hdr, pkt)) = read_wmsg_packet(&mut cli_uds_b).await.unwrap() {
            received.push((hdr.msg_type, pkt));
        }

        let pos = |pred: &dyn Fn(&(WmsgType, Bytes)) -> bool| -> usize {
            received.iter().position(pred).unwrap()
        };
        let idx_open_pipe = pos(&|(t, _)| *t == WmsgType::OpenIRPipe);
        let idx_pipe_1 = pos(&|(t, p)| *t == WmsgType::PipeTransfer && p[4..].contains(&0xA1));
        let idx_inject = pos(&|(t, _)| *t == WmsgType::InjectRIDs);
        let idx_with_fd =
            pos(&|(t, p)| *t == WmsgType::Protocol && p.windows(13).any(|w| w == b"PROTO_WITH_FD"));
        let idx_pipe_2 = pos(&|(t, p)| *t == WmsgType::PipeTransfer && p[4..].contains(&0xB2));
        let idx_shut = pos(&|(t, _)| *t == WmsgType::PipeShutdownW);
        let idx_close = pos(&|(t, _)| *t == WmsgType::Close);
        let idx_open_file = pos(&|(t, _)| *t == WmsgType::OpenFile);

        assert!(idx_open_pipe < idx_pipe_1);
        assert_eq!(
            idx_inject + 1,
            idx_with_fd,
            "InjectRIDs and its paired Protocol packet MUST remain strictly adjacent"
        );
        assert!(idx_with_fd < idx_pipe_2);
        assert!(idx_pipe_2 < idx_shut, "PipeShutdownW must wait for prior PipeTransfer");
        assert!(idx_shut < idx_close);
        assert!(idx_close < idx_open_file);
        assert_eq!(received.len(), 9);

        cli_uds_b.shutdown().await.unwrap();
        drop(cli_uds_b);
        tokio::time::timeout(Duration::from_secs(5), write_task)
            .await
            .unwrap()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), srv_bridge)
            .await
            .unwrap()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), cli_bridge)
            .await
            .unwrap()
            .unwrap();
    }
}

#[tokio::test]
async fn test_e2e_waypipe_large_shm_multilane_popup_commit() {
    let waypipe_path = PathBuf::from("waypipe");
    let dir = TempDirGuard::new("qwp-e2e-shm");
    let certs = generate_keypair_files(dir.path(), "quic-waypipe-server").unwrap();

    // Mock Wayland compositor supporting wl_compositor + wl_shm globals and 3 sequential syncs.
    let comp_sock = dir.path().join("local-wayland-shm");
    let comp_listener = UnixListener::bind(&comp_sock).unwrap();

    let comp_task = tokio::spawn(async move {
        fn wl_msg(obj: u32, op: u16, body: &[u8]) -> Vec<u8> {
            let size = u16::try_from(8 + body.len()).unwrap();
            let mut out = Vec::with_capacity(size as usize);
            out.extend_from_slice(&obj.to_le_bytes());
            out.extend_from_slice(&op.to_le_bytes());
            out.extend_from_slice(&size.to_le_bytes());
            out.extend_from_slice(body);
            out
        }
        fn wl_global(reg_id: u32, name: u32, iface: &str, ver: u32) -> Vec<u8> {
            let mut body = Vec::new();
            body.extend_from_slice(&name.to_le_bytes());
            let s_len = u32::try_from(iface.len() + 1).unwrap();
            body.extend_from_slice(&s_len.to_le_bytes());
            body.extend_from_slice(iface.as_bytes());
            body.push(0);
            while body.len() % 4 != 0 {
                body.push(0);
            }
            body.extend_from_slice(&ver.to_le_bytes());
            wl_msg(reg_id, 0, &body)
        }

        let (mut stream, _) = comp_listener.accept().await.unwrap();
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let mut sync_count = 0u32;
        loop {
            let n = tokio::time::timeout(Duration::from_secs(10), stream.read(&mut tmp))
                .await
                .expect("compositor read timed out")
                .unwrap();
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            while buf.len() >= 8 {
                let obj = u32::from_le_bytes(buf[0..4].try_into().unwrap());
                let op = u16::from_le_bytes(buf[4..6].try_into().unwrap());
                let sz = u16::from_le_bytes(buf[6..8].try_into().unwrap()) as usize;
                if sz < 8 || buf.len() < sz {
                    break;
                }
                let body = buf[8..sz].to_vec();
                buf.drain(..sz);

                if obj == 1 && op == 1 {
                    let reg_id = u32::from_le_bytes(body[0..4].try_into().unwrap());
                    let mut reply = wl_global(reg_id, 1, "wl_compositor", 4);
                    reply.extend_from_slice(&wl_global(reg_id, 2, "wl_shm", 1));
                    stream.write_all(&reply).await.unwrap();
                } else if obj == 1 && op == 0 {
                    let cb_id = u32::from_le_bytes(body[0..4].try_into().unwrap());
                    sync_count += 1;
                    let mut reply = wl_msg(cb_id, 0, &99u32.to_le_bytes());
                    reply.extend_from_slice(&wl_msg(1, 1, &cb_id.to_le_bytes()));
                    stream.write_all(&reply).await.unwrap();
                }
            }
            if sync_count >= 4 {
                break;
            }
        }
        assert_eq!(sync_count, 4, "expected all 4 Wayland sync round-trips");
        let mut sink = [0u8; 64];
        let _ = tokio::time::timeout(Duration::from_secs(2), stream.read(&mut sink)).await;
    });

    let (ready_tx, ready_rx) = oneshot::channel::<SocketAddr>();
    let srv_opts = ServerOpts {
        listen: "127.0.0.1:0".parse().unwrap(),
        cert: certs.server_cert.clone(),
        key: certs.server_key.clone(),
        client_ca: certs.client_cert.clone(),
        waypipe_bin: waypipe_path.clone(),
        socket_dir: dir.path().to_path_buf(),
    };
    let srv_task = tokio::spawn(async move {
        let _ = run_server_with_ready(srv_opts, Some(ready_tx)).await;
    });
    let server_addr = ready_rx.await.unwrap();

    // App exercises multi-lane SHM BufferDiff splits (Lane 1 + Lane 2), small diff update, and ExtendFile.
    let app_script = r#"
import os, socket, struct, array

def pack_str(s):
    b = s.encode() + b"\x00"
    pad = (4 - (len(b) % 4)) % 4
    return struct.pack("<I", len(b)) + b + (b"\x00" * pad)

def wl_msg(obj, op, body=b""):
    return struct.pack("<IHH", obj, op, 8 + len(body)) + body

disp = os.environ["WAYLAND_DISPLAY"]
if not os.path.isabs(disp):
    disp = os.path.join(os.environ["XDG_RUNTIME_DIR"], disp)

s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.connect(disp)
s.settimeout(8.0)

def wait_done(target_cb):
    buf = b""
    while True:
        chunk = s.recv(4096)
        if not chunk:
            raise RuntimeError(f"EOF waiting for callback {target_cb}")
        buf += chunk
        off = 0
        while off + 8 <= len(buf):
            obj, op, sz = struct.unpack_from("<IHH", buf, off)
            if off + sz > len(buf):
                break
            if obj == target_cb and op == 0:
                return
            off += sz
        buf = buf[off:]

s.sendall(wl_msg(1, 1, struct.pack("<I", 2)) + wl_msg(1, 0, struct.pack("<I", 3)))
wait_done(3)

s.sendall(
    wl_msg(2, 0, struct.pack("<I", 1) + pack_str("wl_compositor") + struct.pack("<II", 4, 4))
    + wl_msg(2, 0, struct.pack("<I", 2) + pack_str("wl_shm") + struct.pack("<II", 1, 5))
    + wl_msg(4, 0, struct.pack("<I", 6))
)

fd = os.memfd_create("shm-popup", 0)
size = 600 * 1024
os.ftruncate(fd, size)
# First 500 KiB incompressible -> spans >128 KiB BufferDiff chunks (Lane 2), last 100 KiB compressible (Lane 1)
os.pwrite(fd, os.urandom(500 * 1024) + (b"\x00" * (100 * 1024)), 0)
s.sendmsg(
    [wl_msg(5, 0, struct.pack("<II", 7, size))],
    [(socket.SOL_SOCKET, socket.SCM_RIGHTS, array.array("i", [fd]))],
)
s.sendall(
    wl_msg(7, 0, struct.pack("<IiiiiI", 8, 0, 256, 600, 1024, 0))
    + wl_msg(6, 1, struct.pack("<Iii", 8, 0, 0))
    + wl_msg(6, 2, struct.pack("<iiii", 0, 0, 256, 600))
    + wl_msg(6, 6)
    + wl_msg(1, 0, struct.pack("<I", 9))
)
wait_done(9)

# Small diff commit
os.pwrite(fd, b"\xaa" * 4096, 0)
s.sendall(
    wl_msg(6, 1, struct.pack("<Iii", 8, 0, 0))
    + wl_msg(6, 2, struct.pack("<iiii", 0, 0, 256, 4))
    + wl_msg(6, 6)
    + wl_msg(1, 0, struct.pack("<I", 10))
)
wait_done(10)

# Resize pool (ExtendFile) + popup buffer commit
os.ftruncate(fd, 1024 * 1024)
os.pwrite(fd, os.urandom(512 * 1024), 512 * 1024)
s.sendall(
    wl_msg(7, 2, struct.pack("<i", 1024 * 1024))
    + wl_msg(7, 0, struct.pack("<IiiiiI", 11, 512 * 1024, 256, 512, 1024, 0))
    + wl_msg(6, 1, struct.pack("<Iii", 11, 0, 0))
    + wl_msg(6, 6)
    + wl_msg(1, 0, struct.pack("<I", 12))
)
wait_done(12)
os.close(fd)
s.close()
"#;

    let cli_opts = ClientOpts {
        connect: server_addr,
        server_name: "quic-waypipe-server".to_string(),
        cert: certs.client_cert,
        key: certs.client_key,
        server_ca: certs.server_cert,
        waypipe_bin: waypipe_path,
        socket_dir: dir.path().to_path_buf(),
        profile: None,
        compress: Some("lz4".to_string()),
        no_gpu: true,
        video: None,
        threads: None,
        display: Some(
            dir.path()
                .join("remote-wl-shm")
                .to_string_lossy()
                .into_owned(),
        ),
        single_stream: false,
        bulk_threshold_kb: Some(128),
        audio: AudioMode::None,
        audio_mic: false,
        audio_bitrate_kbps: Some(96),
        xwayland: false,
        congestion: None,
        waypipe_debug: false,
        command: vec![
            "python3".to_string(),
            "-c".to_string(),
            app_script.to_string(),
        ],
        local_wayland_display: Some(comp_sock.to_string_lossy().into_owned()),
        local_pulse_server: None,
        local_pulse_cookie: None,
        diagnostics_ctx: None,
        force_reconfigure: false,
        confirm_dialog_bin_override: None,
    };

    let exit_code = tokio::time::timeout(Duration::from_secs(15), run_client(cli_opts))
        .await
        .expect("SHM E2E client timed out")
        .expect("SHM E2E client failed");
    assert_eq!(exit_code, 0, "multi-lane SHM + ExtendFile waypipe app must exit 0");

    comp_task.await.unwrap();
    srv_task.abort();
}

#[tokio::test]
async fn test_ssh_systemd_user_service_integration() {
    struct SystemdPidCleanup(PathBuf);

    impl Drop for SystemdPidCleanup {
        fn drop(&mut self) {
            if let Ok(pid_str) = std::fs::read_to_string(&self.0) {
                if let Ok(pid) = pid_str.trim().parse::<u32>() {
                    let _ = std::process::Command::new("kill")
                        .arg("-9")
                        .arg(pid.to_string())
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .status();
                }
            }
        }
    }

    let dir = TempDirGuard::new("qwp-ssh-systemd");
    let cfg_dir = dir.path().join("local-config");
    let apps_dir = dir.path().join("local-apps");
    let remote_cfg_dir = dir.path().join("remote-config");
    let remote_desktop_dir = dir.path().join("remote-desktop");
    let systemd_state_dir = dir.path().join("systemd-state");
    std::fs::create_dir_all(&remote_cfg_dir).unwrap();
    std::fs::create_dir_all(&remote_desktop_dir).unwrap();
    std::fs::create_dir_all(&systemd_state_dir).unwrap();
    let _pid_guard = RemotePidCleanup(remote_cfg_dir.clone());

    let systemd_pid_file = systemd_state_dir.join("systemd-server.pid");
    let _systemd_pid_guard = SystemdPidCleanup(systemd_pid_file.clone());
    let systemctl_log = systemd_state_dir.join("systemctl.log");
    let fail_restart_flag = systemd_state_dir.join("fail-restart");

    std::fs::write(
        remote_desktop_dir.join("sysapp.desktop"),
        "[Desktop Entry]\nType=Application\nName=Systemd App\nExec=/usr/bin/true\n",
    )
    .unwrap();

    let quic_port = find_free_udp_port();
    let qwp_srv_bin = PathBuf::from(env!("CARGO_BIN_EXE_quic-waypipe-server"));

    let mock_systemctl = dir.path().join("mock-systemctl.sh");
    make_executable_script(
        &mock_systemctl,
        &format!(
            r#"#!/bin/sh
set -eu
STATE_DIR="{state_dir}"
PID_FILE="$STATE_DIR/systemd-server.pid"
LOG_FILE="$STATE_DIR/systemctl.log"
FAIL_FLAG="$STATE_DIR/fail-restart"
QWP_SRV_BIN="{srv_bin}"
LISTEN_ADDR="127.0.0.1:{quic_port}"

printf '%s\n' "$*" >> "$LOG_FILE"

stop_unit_pid() {{
  if [ -f "$PID_FILE" ]; then
    P=$(cat "$PID_FILE" 2>/dev/null || true)
    rm -f "$PID_FILE"
    if [ -n "$P" ] && kill -0 "$P" 2>/dev/null; then
      kill "$P" 2>/dev/null || true
      i=0
      while [ "$i" -lt 25 ] && kill -0 "$P" 2>/dev/null; do
        sleep 0.05
        i=$((i + 1))
      done
      if kill -0 "$P" 2>/dev/null; then
        kill -9 "$P" 2>/dev/null || true
        sleep 0.05
      fi
    fi
  fi
}}

case "${{1:-}} ${{2:-}}" in
  "--user is-active")
    if [ -f "$PID_FILE" ]; then
      P=$(cat "$PID_FILE" 2>/dev/null || true)
      if [ -n "$P" ] && kill -0 "$P" 2>/dev/null; then
        exit 0
      fi
    fi
    exit 3
    ;;
  "--user is-enabled")
    exit 0
    ;;
  "--user stop")
    stop_unit_pid
    exit 0
    ;;
  "--user restart")
    if [ -f "$FAIL_FLAG" ]; then
      rm -f "$FAIL_FLAG"
      echo "simulated systemd restart failure" >&2
      exit 1
    fi
    stop_unit_pid
    "$QWP_SRV_BIN" \
      --config-dir "$QWP_REMOTE_CONFIG_DIR" \
      --listen "$LISTEN_ADDR" \
      > "$STATE_DIR/systemd-server.log" 2>&1 < /dev/null &
    echo "$!" > "$PID_FILE"
    exit 0
    ;;
  *)
    echo "unexpected systemctl args: $*" >&2
    exit 2
    ;;
esac
"#,
            state_dir = systemd_state_dir.display(),
            srv_bin = qwp_srv_bin.display(),
        ),
    );

    let mock_ssh = dir.path().join("mock-ssh-systemd.sh");
    make_executable_script(
        &mock_ssh,
        &format!(
            r#"#!/bin/sh
set -eu
export QWP_DISABLE_SYSTEMD=0
export QWP_SYSTEMCTL_BIN="{systemctl}"
export QWP_SYSTEMD_UNIT="quic-waypipe-server.service"
export QWP_REMOTE_CONFIG_DIR="{remote_cfg}"
export QWP_DESKTOP_DIRS="{remote_desktop}"
exec /bin/sh -s
"#,
            systemctl = mock_systemctl.display(),
            remote_cfg = remote_cfg_dir.display(),
            remote_desktop = remote_desktop_dir.display(),
        ),
    );

    let client_bin = PathBuf::from("/usr/local/bin/quic-waypipe-client");
    let mut manager = DeviceManager::load_or_init(cfg_dir, apps_dir).unwrap();
    let auth = SshAuth {
        password: None,
        ssh_bin: mock_ssh,
        strict_host_key_checking: false,
    };

    // 1. add_device detects enabled systemd unit, skips REMOTE_BIN check, provisions flat server/,
    // and starts the service via `systemctl --user restart`
    let dev = manager
        .add_device(
            AddDeviceRequest {
                name: "Systemd Host".to_string(),
                host: "127.0.0.1".to_string(),
                quic_port,
                ssh_user: "tester".to_string(),
                ssh_port: 22,
                server_name: None,
                remote_bin: Some("/nonexistent/ignored-when-systemd".to_string()),
            },
            &auth,
        )
        .unwrap();

    let remote_srv_dir = remote_cfg_dir.join("server");
    assert!(remote_srv_dir.join("server-cert.pem").exists());
    assert!(remote_srv_dir.join("server-key.pem").exists());
    assert!(remote_srv_dir.join("client-cert.pem").exists());
    assert!(
        !remote_srv_dir.join("server.pid").exists(),
        "systemd-managed flow must not spawn nohup server.pid"
    );
    let pid1: u32 = std::fs::read_to_string(&systemd_pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(
        std::fs::read_to_string(&systemctl_log)
            .unwrap()
            .contains("--user restart quic-waypipe-server.service")
    );

    assert_eq!(
        fetch_remote_apps(
            dev.connect_addr().unwrap(),
            &dev.server_name,
            &dev.client_cert_path(),
            &dev.client_key_path(),
            &dev.server_ca_path(),
        )
        .await
        .unwrap()
        .len(),
        1
    );

    // 2. start_remote_server restarts via systemd and works cleanly
    manager.start_remote_server(&dev.id, &auth).unwrap();
    let pid2: u32 = std::fs::read_to_string(&systemd_pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_ne!(pid1, pid2);
    assert_eq!(
        fetch_remote_apps(
            dev.connect_addr().unwrap(),
            &dev.server_name,
            &dev.client_cert_path(),
            &dev.client_key_path(),
            &dev.server_ca_path(),
        )
        .await
        .unwrap()
        .len(),
        1
    );

    // 3. reissue_certificates rotates certs via systemd restart: old rejected, new accepted
    let old_client_cert = dir.path().join("old-sys-client-cert.pem");
    let old_client_key = dir.path().join("old-sys-client-key.pem");
    std::fs::copy(dev.client_cert_path(), &old_client_cert).unwrap();
    std::fs::copy(dev.client_key_path(), &old_client_key).unwrap();

    let updated = manager
        .reissue_certificates(&dev.id, &auth, &client_bin)
        .unwrap();
    let pid3: u32 = std::fs::read_to_string(&systemd_pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_ne!(pid2, pid3);

    assert!(
        fetch_remote_apps(
            updated.connect_addr().unwrap(),
            &updated.server_name,
            &old_client_cert,
            &old_client_key,
            &updated.server_ca_path(),
        )
        .await
        .is_err()
    );
    assert_eq!(
        fetch_remote_apps(
            updated.connect_addr().unwrap(),
            &updated.server_name,
            &updated.client_cert_path(),
            &updated.client_key_path(),
            &updated.server_ca_path(),
        )
        .await
        .unwrap()
        .len(),
        1
    );

    // 4. Restart failure during reissue rolls back server certs, restores active systemd unit via
    // rollback restart, keeps local certs intact, and preserves connectivity
    let srv_scert_before = std::fs::read(remote_srv_dir.join("server-cert.pem")).unwrap();
    let srv_skey_before = std::fs::read(remote_srv_dir.join("server-key.pem")).unwrap();
    let srv_ccert_before = std::fs::read(remote_srv_dir.join("client-cert.pem")).unwrap();
    let cli_scert_before = std::fs::read(updated.server_ca_path()).unwrap();
    let cli_ccert_before = std::fs::read(updated.client_cert_path()).unwrap();
    let cli_ckey_before = std::fs::read(updated.client_key_path()).unwrap();

    std::fs::write(&fail_restart_flag, "1\n").unwrap();
    let err = manager
        .reissue_certificates(&updated.id, &auth, &client_bin)
        .expect_err("reissue must fail when systemctl restart exits non-zero");
    assert!(format!("{err:#}").contains("simulated systemd restart failure"));

    assert_eq!(std::fs::read(remote_srv_dir.join("server-cert.pem")).unwrap(), srv_scert_before);
    assert_eq!(std::fs::read(remote_srv_dir.join("server-key.pem")).unwrap(), srv_skey_before);
    assert_eq!(std::fs::read(remote_srv_dir.join("client-cert.pem")).unwrap(), srv_ccert_before);
    assert_eq!(std::fs::read(updated.server_ca_path()).unwrap(), cli_scert_before);
    assert_eq!(std::fs::read(updated.client_cert_path()).unwrap(), cli_ccert_before);
    assert_eq!(std::fs::read(updated.client_key_path()).unwrap(), cli_ckey_before);

    assert_eq!(
        fetch_remote_apps(
            updated.connect_addr().unwrap(),
            &updated.server_name,
            &updated.client_cert_path(),
            &updated.client_key_path(),
            &updated.server_ca_path(),
        )
        .await
        .unwrap()
        .len(),
        1
    );

    // 5. remove_device stops systemd unit and deletes server directory
    manager
        .remove_device(&updated.id, Some(&auth), false)
        .unwrap();
    assert!(!remote_srv_dir.exists());
    assert!(!systemd_pid_file.exists());
    let log_text = std::fs::read_to_string(&systemctl_log).unwrap();
    assert!(log_text.contains("--user stop quic-waypipe-server.service"));
}

async fn setup_quic_pair_with_profile(
    cert_dir: &TempDirGuard,
    preset: ProfilePreset,
) -> (Endpoint, Endpoint, quinn::Connection, quinn::Connection) {
    let certs = generate_keypair_files(cert_dir.path(), "quic-waypipe-server").unwrap();
    let quic_settings = NetworkProfile::from_preset(preset).quic;
    let server_cfg = build_server_config_with_settings(
        &certs.server_cert,
        &certs.server_key,
        &certs.client_cert,
        &quic_settings,
    )
    .unwrap();
    let client_cfg = build_client_config_with_settings(
        &certs.client_cert,
        &certs.client_key,
        &certs.server_cert,
        &quic_settings,
    )
    .unwrap();

    let server_ep = Endpoint::server(server_cfg, "127.0.0.1:0".parse().unwrap()).unwrap();
    let server_addr = server_ep.local_addr().unwrap();
    let mut client_ep = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    client_ep.set_default_client_config(client_cfg);

    let accept_fut = async { server_ep.accept().await.unwrap().await.unwrap() };
    let connect_fut = async {
        client_ep
            .connect(server_addr, "quic-waypipe-server")
            .unwrap()
            .await
            .unwrap()
    };
    let (server_conn, client_conn) = tokio::join!(accept_fut, connect_fut);
    (server_ep, client_ep, server_conn, client_conn)
}

async fn open_v2_pair(
    server_conn: &quinn::Connection,
    client_conn: &quinn::Connection,
) -> (
    (quinn::SendStream, quinn::RecvStream),
    (quinn::SendStream, quinn::RecvStream),
    (quinn::SendStream, quinn::RecvStream),
    (quinn::SendStream, quinn::RecvStream),
) {
    let mut srv_lanes: [Option<(quinn::SendStream, quinn::RecvStream)>; 2] = [None, None];
    for idx in 0u8..2u8 {
        let (mut s, r) = server_conn.open_bi().await.unwrap();
        s.write_all(&[idx]).await.unwrap();
        srv_lanes[idx as usize] = Some((s, r));
    }
    let mut cli_lanes: [Option<(quinn::SendStream, quinn::RecvStream)>; 2] = [None, None];
    for _ in 0..2 {
        let (cs, mut cr) = client_conn.accept_bi().await.unwrap();
        let mut tag = [0u8; 1];
        cr.read_exact(&mut tag).await.unwrap();
        cli_lanes[tag[0] as usize] = Some((cs, cr));
    }
    (
        srv_lanes[0].take().unwrap(),
        srv_lanes[1].take().unwrap(),
        cli_lanes[0].take().unwrap(),
        cli_lanes[1].take().unwrap(),
    )
}

#[tokio::test]
async fn test_v2_no_starvation_under_large_uncompressed_frames_and_opus_audio() {
    let dir = TempDirGuard::new("qwp-nostarve");
    let (_srv_ep, _cli_ep, server_conn, client_conn) =
        setup_quic_pair_with_profile(&dir, ProfilePreset::Lan).await;

    let (srv_core, srv_pipe, cli_core, cli_pipe) =
        open_v2_pair(&server_conn, &client_conn).await;

    // Concurrent bidirectional Opus stream (AUDIO_STREAM_PRIORITY = 90 > DISPLAY_CORE_PRIORITY = 60).
    let (mut srv_audio_send, srv_audio_recv) = server_conn.open_bi().await.unwrap();
    write_audio_opus_header(&mut srv_audio_send, true).await.unwrap();
    let (cli_audio_send, mut cli_audio_recv) = client_conn.accept_bi().await.unwrap();
    let mut ahdr = [0u8; 2];
    cli_audio_recv.read_exact(&mut ahdr).await.unwrap();
    assert_eq!(ahdr, [MODE_AUDIO_OPUS, 1]);

    let (srv_uds_a, srv_uds_b) = UnixStream::pair().unwrap();
    let (cli_uds_a, cli_uds_b) = UnixStream::pair().unwrap();

    let srv_bridge = tokio::spawn(async move {
        bridge_uds_and_quic_v2(srv_uds_b, srv_core, srv_pipe, true)
            .await
            .unwrap()
    });
    let cli_bridge = tokio::spawn(async move {
        bridge_uds_and_quic_v2(cli_uds_a, cli_core, cli_pipe, false)
            .await
            .unwrap()
    });

    // Bidirectional Opus frames (30 frames each direction).
    let audio_frames = 30usize;
    let spk_frames = generate_stereo_sine_frames(440.0, audio_frames, 12_000.0);
    let mic_frames = generate_stereo_sine_frames(880.0, audio_frames, 10_000.0);
    let (srv_spk_tx, srv_spk_rx) = tokio::sync::mpsc::channel::<Vec<i16>>(64);
    let (cli_spk_tx, mut cli_spk_rx) = tokio::sync::mpsc::channel::<Vec<i16>>(64);
    let (cli_mic_tx, cli_mic_rx) = tokio::sync::mpsc::channel::<Vec<i16>>(64);
    let (srv_mic_tx, mut srv_mic_rx) = tokio::sync::mpsc::channel::<Vec<i16>>(64);

    let feed_audio = tokio::spawn(async move {
        for (sf, mf) in spk_frames.into_iter().zip(mic_frames.into_iter()) {
            srv_spk_tx.send(sf).await.unwrap();
            cli_mic_tx.send(mf).await.unwrap();
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    });
    let opus_enc_spk = tokio::spawn(async move {
        encode_pcm_channel_to_quic(srv_spk_rx, srv_audio_send, 128, false)
            .await
            .unwrap()
    });
    let opus_dec_spk = tokio::spawn(async move {
        decode_quic_to_pcm_channel(cli_audio_recv, cli_spk_tx)
            .await
            .unwrap()
    });
    let opus_enc_mic = tokio::spawn(async move {
        encode_pcm_channel_to_quic(cli_mic_rx, cli_audio_send, 64, true)
            .await
            .unwrap()
    });
    let opus_dec_mic = tokio::spawn(async move {
        decode_quic_to_pcm_channel(srv_audio_recv, srv_mic_tx)
            .await
            .unwrap()
    });

    // Build 20 uncompressed-sized frames (20 x 1 MiB BufferFill + BufferDiff + Protocol commit/cursor)
    // and 200 concurrent Client -> Server mouse/input Protocol packets.
    let init_hdr = [0x8c, 0x0a, 0x01, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    let mut expected_s2c = Vec::new();
    for i in 0u8..20u8 {
        expected_s2c.push(make_packet(WmsgType::BufferFill, &vec![i.wrapping_add(1); 1024 * 1024]));
        expected_s2c.push(make_packet(WmsgType::BufferDiff, &vec![i.wrapping_add(2); 4 * 1024]));
        expected_s2c.push(make_packet(
            WmsgType::Protocol,
            format!("COMMIT_{i}").as_bytes(),
        ));
        expected_s2c.push(make_packet(
            WmsgType::Protocol,
            format!("CURSOR_{i}").as_bytes(),
        ));
    }
    let mut expected_c2s = Vec::new();
    for i in 0u32..200u32 {
        expected_c2s.push(make_packet(
            WmsgType::Protocol,
            format!("MOUSE_MOVE_{i}").as_bytes(),
        ));
        if i % 20 == 0 {
            expected_c2s.push(make_packet(WmsgType::AckNblocks, &i.to_le_bytes()));
        }
    }

    let (mut srv_uds_r, mut srv_uds_w) = srv_uds_a.into_split();
    let (mut cli_uds_r, mut cli_uds_w) = cli_uds_b.into_split();

    let s2c_to_send = expected_s2c.clone();
    let s2c_writer = tokio::spawn(async move {
        srv_uds_w.write_all(&init_hdr).await.unwrap();
        for pkt in &s2c_to_send {
            srv_uds_w.write_all(pkt).await.unwrap();
        }
        srv_uds_w.shutdown().await.unwrap();
    });

    let c2s_to_send = expected_c2s.clone();
    let c2s_writer = tokio::spawn(async move {
        for pkt in &c2s_to_send {
            cli_uds_w.write_all(pkt).await.unwrap();
        }
        cli_uds_w.shutdown().await.unwrap();
    });

    let s2c_reader = tokio::spawn(async move {
        let mut got_init = [0u8; SERVER_INIT_HEADER_LEN];
        cli_uds_r.read_exact(&mut got_init).await.unwrap();
        assert_eq!(got_init, init_hdr);
        let mut got = Vec::new();
        while let Some((_hdr, pkt)) = read_wmsg_packet(&mut cli_uds_r).await.unwrap() {
            got.push(pkt.to_vec());
        }
        got
    });

    let c2s_reader = tokio::spawn(async move {
        let mut got = Vec::new();
        while let Some((_hdr, pkt)) = read_wmsg_packet(&mut srv_uds_r).await.unwrap() {
            got.push(pkt.to_vec());
        }
        got
    });

    let (got_s2c, got_c2s) = tokio::time::timeout(Duration::from_secs(15), async {
        tokio::try_join!(s2c_reader, c2s_reader).unwrap()
    })
    .await
    .expect("large uncompressed frames + mouse input starved or timed out");

    assert_eq!(got_s2c.len(), expected_s2c.len());
    for (idx, (g, e)) in got_s2c.iter().zip(expected_s2c.iter()).enumerate() {
        assert_eq!(g, e, "S2C packet #{idx} mismatch");
    }
    assert_eq!(got_c2s.len(), expected_c2s.len());
    for (idx, (g, e)) in got_c2s.iter().zip(expected_c2s.iter()).enumerate() {
        assert_eq!(g, e, "C2S packet #{idx} mismatch");
    }

    tokio::time::timeout(Duration::from_secs(5), async {
        s2c_writer.await.unwrap();
        c2s_writer.await.unwrap();
        let _ = srv_bridge.await.unwrap();
        let _ = cli_bridge.await.unwrap();
        feed_audio.await.unwrap();
        assert_eq!(opus_enc_spk.await.unwrap(), audio_frames as u64);
        assert_eq!(opus_dec_spk.await.unwrap(), audio_frames as u64);
        assert_eq!(opus_enc_mic.await.unwrap(), audio_frames as u64);
        assert_eq!(opus_dec_mic.await.unwrap(), audio_frames as u64);
    })
    .await
    .expect("bridge or Opus audio tasks failed to finish cleanly");

    let mut spk_count = 0;
    while let Some(pcm) = cli_spk_rx.recv().await {
        assert!(frame_rms(&pcm) > 100.0);
        spk_count += 1;
    }
    let mut mic_count = 0;
    while let Some(pcm) = srv_mic_rx.recv().await {
        assert!(frame_rms(&pcm) > 100.0);
        mic_count += 1;
    }
    assert_eq!(spk_count, audio_frames);
    assert_eq!(mic_count, audio_frames);
}

#[tokio::test]
async fn test_v2_inbound_backpressure_bounded_memory() {
    let dir = TempDirGuard::new("qwp-backpressure");
    let (_srv_ep, _cli_ep, server_conn, client_conn) =
        setup_quic_pair_with_profile(&dir, ProfilePreset::Lan).await;
    let (srv_core, srv_pipe, cli_core, cli_pipe) =
        open_v2_pair(&server_conn, &client_conn).await;

    let (mut srv_uds_a, srv_uds_b) = UnixStream::pair().unwrap();
    let (cli_uds_a, mut cli_uds_b) = UnixStream::pair().unwrap();

    let srv_bridge = tokio::spawn(async move {
        bridge_uds_and_quic_v2(srv_uds_b, srv_core, srv_pipe, true)
            .await
            .unwrap()
    });
    let cli_bridge = tokio::spawn(async move {
        bridge_uds_and_quic_v2(cli_uds_a, cli_core, cli_pipe, false)
            .await
            .unwrap()
    });

    let init_hdr = [0x8c, 0x0a, 0x01, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    srv_uds_a.write_all(&init_hdr).await.unwrap();
    let mut got_init = [0u8; SERVER_INIT_HEADER_LEN];
    cli_uds_b.read_exact(&mut got_init).await.unwrap();
    assert_eq!(got_init, init_hdr);

    // Pause reading on cli_uds_b while pushing 48 x 512 KiB (24 MiB), exceeding bounded buffers
    // (~4 MiB outbound + 4 MiB QUIC stream RWND + 4 MiB inbound). Writer MUST hit backpressure!
    let frame_count = 48usize;
    let pkts: Vec<Vec<u8>> = (0..frame_count)
        .map(|i| make_packet(WmsgType::BufferFill, &vec![(i as u8).wrapping_add(1); 512 * 1024]))
        .collect();
    let pkts_send = pkts.clone();
    let mut write_task = tokio::spawn(async move {
        for pkt in &pkts_send {
            srv_uds_a.write_all(pkt).await.unwrap();
        }
        srv_uds_a.shutdown().await.unwrap();
    });

    let stalled = tokio::time::timeout(Duration::from_millis(350), &mut write_task).await;
    assert!(
        stalled.is_err(),
        "writer unexpectedly dumped all 24 MiB while downstream UDS was stalled (backpressure broken)"
    );

    // Resume reading on cli_uds_b and verify all 48 packets arrive strictly in order.
    let mut got = Vec::with_capacity(frame_count);
    while let Some((_hdr, pkt)) = tokio::time::timeout(
        Duration::from_secs(10),
        read_wmsg_packet(&mut cli_uds_b),
    )
    .await
    .expect("timed out draining after UDS resume")
    .unwrap()
    {
        got.push(pkt.to_vec());
    }
    assert_eq!(got.len(), frame_count);
    for (i, (g, e)) in got.iter().zip(pkts.iter()).enumerate() {
        assert_eq!(g, e, "packet #{i} mismatch after backpressure resume");
    }

    cli_uds_b.shutdown().await.unwrap();
    drop(cli_uds_b);
    tokio::time::timeout(Duration::from_secs(5), write_task)
        .await
        .unwrap()
        .unwrap();
    let srv_stats = tokio::time::timeout(Duration::from_secs(5), srv_bridge)
        .await
        .unwrap()
        .unwrap();
    let cli_stats = tokio::time::timeout(Duration::from_secs(5), cli_bridge)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(cli_stats.inbound, srv_stats.outbound);
}

#[tokio::test]
async fn test_v2_pipe_transfer_does_not_block_protocol_or_buffers_and_close_waits() {
    let dir = TempDirGuard::new("qwp-pipe-bypass");
    let (_srv_ep, _cli_ep, server_conn, client_conn) =
        setup_quic_pair_with_profile(&dir, ProfilePreset::Lan).await;
    let (srv_core, srv_pipe, cli_core, cli_pipe) =
        open_v2_pair(&server_conn, &client_conn).await;

    let (mut srv_uds_a, srv_uds_b) = UnixStream::pair().unwrap();
    let (cli_uds_a, mut cli_uds_b) = UnixStream::pair().unwrap();

    let srv_bridge = tokio::spawn(async move {
        bridge_uds_and_quic_v2(srv_uds_b, srv_core, srv_pipe, true)
            .await
            .unwrap()
    });
    let cli_bridge = tokio::spawn(async move {
        bridge_uds_and_quic_v2(cli_uds_a, cli_core, cli_pipe, false)
            .await
            .unwrap()
    });

    let init_hdr = [0x8c, 0x0a, 0x01, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    let pkt_open_pipe = make_packet(WmsgType::OpenIRPipe, b"PIPE_ID_1");
    let pkt_pipe_1 = make_packet(WmsgType::PipeTransfer, &vec![0xA1; 512 * 1024]);
    let pkt_pipe_2 = make_packet(WmsgType::PipeTransfer, &vec![0xA2; 512 * 1024]);
    let pkt_pipe_3 = make_packet(WmsgType::PipeTransfer, &vec![0xA3; 512 * 1024]);
    let pkt_pipe_4 = make_packet(WmsgType::PipeTransfer, &vec![0xA4; 512 * 1024]);
    let pkt_buf_fill = make_packet(WmsgType::BufferFill, &vec![0xB1; 512 * 1024]);
    let pkt_buf_diff = make_packet(WmsgType::BufferDiff, &vec![0xB2; 8 * 1024]);
    let pkt_input_ping = make_packet(WmsgType::Protocol, b"INPUT_PING");
    let pkt_pipe_shut = make_packet(WmsgType::PipeShutdownW, b"PIPE_SHUT");
    let pkt_close = make_packet(WmsgType::Close, b"CLOSE_ALL");
    let pkt_after_close = make_packet(WmsgType::OpenFile, b"POST_CLOSE");

    let write_task = tokio::spawn(async move {
        srv_uds_a.write_all(&init_hdr).await.unwrap();
        srv_uds_a.write_all(&pkt_open_pipe).await.unwrap();
        srv_uds_a.write_all(&pkt_pipe_1).await.unwrap();
        srv_uds_a.write_all(&pkt_pipe_2).await.unwrap();
        srv_uds_a.write_all(&pkt_pipe_3).await.unwrap();
        srv_uds_a.write_all(&pkt_pipe_4).await.unwrap();
        srv_uds_a.write_all(&pkt_buf_fill).await.unwrap();
        srv_uds_a.write_all(&pkt_buf_diff).await.unwrap();
        srv_uds_a.write_all(&pkt_input_ping).await.unwrap();
        srv_uds_a.write_all(&pkt_pipe_shut).await.unwrap();
        srv_uds_a.write_all(&pkt_close).await.unwrap();
        srv_uds_a.write_all(&pkt_after_close).await.unwrap();
        srv_uds_a.shutdown().await.unwrap();
    });

    let mut got_init = [0u8; SERVER_INIT_HEADER_LEN];
    cli_uds_b.read_exact(&mut got_init).await.unwrap();
    assert_eq!(got_init, init_hdr);

    let mut received = Vec::new();
    while let Some((hdr, pkt)) = read_wmsg_packet(&mut cli_uds_b).await.unwrap() {
        received.push((hdr.msg_type, pkt));
    }
    assert_eq!(received.len(), 11);

    let pos = |pred: &dyn Fn(&(WmsgType, Bytes)) -> bool| -> usize {
        received.iter().position(pred).unwrap()
    };
    let idx_open_pipe = pos(&|(t, _)| *t == WmsgType::OpenIRPipe);
    let idx_pipe_1 = pos(&|(t, p)| *t == WmsgType::PipeTransfer && p[4..].contains(&0xA1));
    let idx_pipe_4 = pos(&|(t, p)| *t == WmsgType::PipeTransfer && p[4..].contains(&0xA4));
    let idx_buf_fill = pos(&|(t, _)| *t == WmsgType::BufferFill);
    let idx_buf_diff = pos(&|(t, _)| *t == WmsgType::BufferDiff);
    let idx_ping = pos(&|(t, p)| *t == WmsgType::Protocol && p.windows(10).any(|w| w == b"INPUT_PING"));
    let idx_shut = pos(&|(t, _)| *t == WmsgType::PipeShutdownW);
    let idx_close = pos(&|(t, _)| *t == WmsgType::Close);
    let idx_after = pos(&|(t, _)| *t == WmsgType::OpenFile);

    assert!(idx_open_pipe < idx_pipe_1);
    assert!(idx_pipe_1 < idx_pipe_4);
    assert!(idx_buf_fill < idx_buf_diff);
    assert!(idx_buf_diff < idx_ping);
    assert!(idx_pipe_4 < idx_shut, "PipeShutdownW must stay ordered after PipeTransfer");
    assert!(idx_shut < idx_close, "Close barrier MUST wait for PipeShutdownW");
    assert!(idx_close < idx_after, "Post-Close OpenFile MUST arrive after Close");

    cli_uds_b.shutdown().await.unwrap();
    drop(cli_uds_b);
    tokio::time::timeout(Duration::from_secs(5), write_task)
        .await
        .unwrap()
        .unwrap();
    let srv_stats = tokio::time::timeout(Duration::from_secs(5), srv_bridge)
        .await
        .unwrap()
        .unwrap();
    let cli_stats = tokio::time::timeout(Duration::from_secs(5), cli_bridge)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(srv_stats.outbound[0].pkts, 6);
    assert_eq!(srv_stats.outbound[2].pkts, 5);
    assert_eq!(cli_stats.inbound, srv_stats.outbound);
}

#[tokio::test]
async fn test_control_stream_nonblocking_under_data_saturation() {
    let dir = TempDirGuard::new("qwp-ctrl-sat");
    let certs = generate_keypair_files(dir.path(), "quic-waypipe-server").unwrap();

    // Mock waypipe binary: connects UDS channel #1, floods 512 KiB BufferFill packets to saturate
    // Server -> Client data path, then opens UDS channel #2 and completes a Protocol handshake.
    let mock_waypipe = dir.path().join("mock-waypipe.py");
    make_executable_script(
        &mock_waypipe,
        r#"#!/usr/bin/env python3
import os, socket, struct, sys, time

sock_path = None
args = sys.argv[1:]
for i, a in enumerate(args):
    if a == "-s" and i + 1 < len(args):
        sock_path = args[i + 1]

if "server" not in args or not sock_path:
    sys.exit(2)

def make_pkt(tag, payload):
    unpadded = 4 + len(payload)
    wire = (unpadded + 3) & ~3
    hdr = (unpadded << 5) | (tag & 0x1f)
    return struct.pack("<I", hdr) + payload + (b"\x00" * (wire - unpadded))

s1 = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s1.connect(sock_path)
s1.sendall(b"\x8c\x0a\x01\x00" + b"\x00" * 12)
fill = make_pkt(5, b"\xaa" * (512 * 1024))
for _ in range(16):
    s1.sendall(fill)

s2 = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s2.connect(sock_path)
s2.sendall(b"\x8c\x0a\x02\x00" + b"\x00" * 12)
s2.sendall(make_pkt(0, b"CH2_OK"))

# Keep sockets open briefly until client closes or timeout.
time.sleep(0.6)
s1.close()
s2.close()
"#,
    );

    let (ready_tx, ready_rx) = oneshot::channel::<SocketAddr>();
    let srv_opts = ServerOpts {
        listen: "127.0.0.1:0".parse().unwrap(),
        cert: certs.server_cert.clone(),
        key: certs.server_key.clone(),
        client_ca: certs.client_cert.clone(),
        waypipe_bin: mock_waypipe,
        socket_dir: dir.path().to_path_buf(),
    };
    let srv_task = tokio::spawn(async move {
        let _ = run_server_with_ready(srv_opts, Some(ready_tx)).await;
    });
    let server_addr = ready_rx.await.unwrap();

    let quic_settings = NetworkProfile::from_preset(ProfilePreset::Lan).quic;
    let cli_cfg = build_client_config_with_settings(
        &certs.client_cert,
        &certs.client_key,
        &certs.server_cert,
        &quic_settings,
    )
    .unwrap();
    let mut ep = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    ep.set_default_client_config(cli_cfg);
    let conn = ep
        .connect(server_addr, "quic-waypipe-server")
        .unwrap()
        .await
        .unwrap();

    let (mut ctrl_send, mut ctrl_recv) = conn.open_bi().await.unwrap();
    let init = quic_waypipe_core::control::SessionInit {
        command: vec!["dummy".to_string()],
        compress: "none".to_string(),
        no_gpu: true,
        video: None,
        display: None,
        mode: quic_waypipe_core::control::BridgeMode::MultiStream,
        bulk_threshold_kb: 512,
        audio: AudioMode::None,
        audio_mic: false,
        audio_bitrate_kbps: 128,
        pulse_cookie: None,
        threads: None,
        audio_fec_loss_perc: 0,
        audio_dtx: false,
        runtime_params: None,
        xwayland: false,
        waypipe_debug: false,
        video_explicit: false,
        forward_remote_logs: false,
    };
    write_control_msg(&mut ctrl_send, &ControlMsg::Init(Box::new(init)))
        .await
        .unwrap();
    match read_control_msg(&mut ctrl_recv).await.unwrap() {
        Some(ControlMsg::Ready { .. }) => {}
        other => panic!("expected Ready, got {other:?}"),
    }

    // Accept the 2 lanes of channel #1 and 2 lanes of channel #2 while sending control Pings.
    let mut opened_channels = std::collections::HashMap::<u64, u8>::new();
    let mut drain_tasks = Vec::new();
    let accept_task = {
        let conn = conn.clone();
        tokio::spawn(async move {
            for _ in 0..4 {
                let (_s, mut r) = conn.accept_bi().await.unwrap();
                let mut hdr = [0u8; 10];
                r.read_exact(&mut hdr).await.unwrap();
                assert_eq!(hdr[0], 0x02);
                let ch_id = u64::from_le_bytes(hdr[2..10].try_into().unwrap());
                *opened_channels.entry(ch_id).or_default() += 1;
                // Slowly drain so channel #1 creates active backpressure during Pings.
                drain_tasks.push(tokio::spawn(async move {
                    let mut buf = [0u8; 8192];
                    while let Ok(Some(_)) = r.read(&mut buf).await {}
                }));
            }
            opened_channels
        })
    };

    // Send Ping burst while data channel #1 is saturating Server -> Client; Pong must arrive fast.
    for nonce in 100u64..105u64 {
        write_control_msg(&mut ctrl_send, &ControlMsg::Ping(nonce))
            .await
            .unwrap();
        let got_pong = tokio::time::timeout(Duration::from_secs(1), async {
            match read_control_msg(&mut ctrl_recv).await.unwrap() {
                Some(ControlMsg::Pong(n)) if n == nonce => {}
                other => panic!("unexpected control message during Ping test: {other:?}"),
            }
        })
        .await;
        assert!(got_pong.is_ok(), "Ping {nonce} timed out under data saturation");
    }

    let ch_map = tokio::time::timeout(Duration::from_secs(3), accept_task)
        .await
        .expect("accepting channels timed out under saturation")
        .unwrap();
    assert_eq!(ch_map.get(&1), Some(&2));
    assert_eq!(ch_map.get(&2), Some(&2));

    conn.close(0u32.into(), b"done");
    srv_task.abort();
}

#[tokio::test]
async fn test_audio_pulse_priority_preserved_and_opus_drop_oldest_nonblocking_join() {
    let dir = TempDirGuard::new("qwp-audio-prio");
    let certs = generate_keypair_files(dir.path(), "quic-waypipe-server").unwrap();

    // Part A: bridge_audio_pulse_stream preserves AUDIO_STREAM_PRIORITY (90) instead of overwriting to 50.
    {
        let (_srv_ep, _cli_ep, server_conn, client_conn) = setup_quic_pair(&dir).await;
        let (mut srv_send, srv_recv) = server_conn.open_bi().await.unwrap();
        write_audio_pulse_header(&mut srv_send, 1).await.unwrap();
        assert_eq!(srv_send.priority().unwrap(), AUDIO_STREAM_PRIORITY);

        let (cli_send, mut cli_recv) = client_conn.accept_bi().await.unwrap();
        let mut pulse_hdr = [0u8; 9];
        cli_recv.read_exact(&mut pulse_hdr).await.unwrap();
        assert_eq!(pulse_hdr[0], MODE_AUDIO_PULSE);
        assert_eq!(u64::from_le_bytes(pulse_hdr[1..9].try_into().unwrap()), 1);

        let (mut srv_uds_a, srv_uds_b) = UnixStream::pair().unwrap();
        let (cli_uds_a, mut cli_uds_b) = UnixStream::pair().unwrap();

        let srv_task = tokio::spawn(async move {
            bridge_audio_pulse_stream(srv_uds_b, srv_send, srv_recv)
                .await
                .unwrap();
        });
        let cli_task = tokio::spawn(async move {
            bridge_audio_pulse_stream(cli_uds_a, cli_send, cli_recv)
                .await
                .unwrap();
        });

        srv_uds_a.write_all(b"PULSE_AUDIO_CHECK").await.unwrap();
        srv_uds_a.shutdown().await.unwrap();
        let mut buf = Vec::new();
        cli_uds_b.read_to_end(&mut buf).await.unwrap();
        assert_eq!(buf, b"PULSE_AUDIO_CHECK");
        cli_uds_b.shutdown().await.unwrap();
        srv_task.await.unwrap();
        cli_task.await.unwrap();
    }

    // Use tiny stream_receive_window (8 KiB) to test Opus encoder drop-oldest + sequence gap PLC
    // AND abrupt close non-blocking join on current_thread runtime!
    let mut srv_quic = NetworkProfile::from_preset(ProfilePreset::Lan).quic;
    srv_quic.stream_receive_window_bytes = 8 * 1024;
    let mut cli_quic = NetworkProfile::from_preset(ProfilePreset::Lan).quic;
    cli_quic.stream_receive_window_bytes = 8 * 1024;
    cli_quic.receive_window_bytes = 16 * 1024;

    let server_cfg = build_server_config_with_settings(
        &certs.server_cert,
        &certs.server_key,
        &certs.client_cert,
        &srv_quic,
    )
    .unwrap();
    let client_cfg = build_client_config_with_settings(
        &certs.client_cert,
        &certs.client_key,
        &certs.server_cert,
        &cli_quic,
    )
    .unwrap();

    let srv_ep = Endpoint::server(server_cfg, "127.0.0.1:0".parse().unwrap()).unwrap();
    let srv_addr = srv_ep.local_addr().unwrap();
    let mut cli_ep = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    cli_ep.set_default_client_config(client_cfg);

    let (server_conn, client_conn) = tokio::join!(
        async { srv_ep.accept().await.unwrap().await.unwrap() },
        async {
            cli_ep
                .connect(srv_addr, "quic-waypipe-server")
                .unwrap()
                .await
                .unwrap()
        }
    );

    // Part B: Pause Opus receiver while pumping 300 frames -> encoder drops excess & advances seq;
    // then drain 20 frames and send 10 more so an internal sequence gap is observable on the receiver.
    let (mut opus_send, _) = server_conn.open_bi().await.unwrap();
    write_audio_opus_header(&mut opus_send, false).await.unwrap();
    let (_, mut opus_recv) = client_conn.accept_bi().await.unwrap();
    let mut opus_hdr = [0u8; 2];
    opus_recv.read_exact(&mut opus_hdr).await.unwrap();
    assert_eq!(opus_hdr, [MODE_AUDIO_OPUS, 0]);

    let (pcm_tx, pcm_rx) = tokio::sync::mpsc::channel::<Vec<i16>>(512);
    let initial_frames = generate_stereo_sine_frames(440.0, 300, 12_000.0);
    for f in initial_frames {
        pcm_tx.send(f).await.unwrap();
    }

    let enc_task = tokio::spawn(async move {
        encode_pcm_channel_to_quic_with_control(
            pcm_rx,
            opus_send,
            OpusRuntimeControl::default(),
            false,
            None,
            None,
        )
        .await
    });

    // Keep receiver stalled so QUIC flow control fills and enc_tx drops old frames while advancing next_seq.
    tokio::time::sleep(Duration::from_millis(200)).await;

    let mut rx_seqs = Vec::new();
    for _ in 0..20 {
        if let Some((seq, _pkt)) = tokio::time::timeout(
            Duration::from_secs(5),
            read_opus_frame(&mut opus_recv),
        )
        .await
        .expect("timed out reading initial Opus frames")
        .unwrap()
        {
            rx_seqs.push(seq);
        }
    }

    // Send 10 more frames after freeing flow-control credit, then close input.
    let tail_frames = generate_stereo_sine_frames(440.0, 10, 12_000.0);
    for f in tail_frames {
        pcm_tx.send(f).await.unwrap();
    }
    drop(pcm_tx);

    while let Some((seq, _pkt)) = tokio::time::timeout(
        Duration::from_secs(5),
        read_opus_frame(&mut opus_recv),
    )
    .await
    .expect("timed out draining remaining Opus frames")
    .unwrap()
    {
        rx_seqs.push(seq);
    }

    let sent_count = tokio::time::timeout(Duration::from_secs(5), enc_task)
        .await
        .expect("enc_task timed out")
        .unwrap()
        .unwrap();
    assert_eq!(sent_count as usize, rx_seqs.len());
    assert!(
        rx_seqs.len() < 310,
        "expected Opus encoder to drop excess frames when QUIC flow-controlled, got {}",
        rx_seqs.len()
    );
    assert!(
        rx_seqs.windows(2).any(|w| w[1] > w[0] + 1),
        "expected internal sequence gap after frame drops so receiver PLC can trigger (seqs: {rx_seqs:?})"
    );

    // Part C: Abrupt stream stop while pcm_tx is still held open MUST NOT hang current_thread join(),
    // and decode_quic_to_pcm_channel must also exit cleanly when peer SendStream finishes/resets.
    let (mut abrupt_send, _) = server_conn.open_bi().await.unwrap();
    write_audio_opus_header(&mut abrupt_send, false).await.unwrap();
    let (_, mut abrupt_recv) = client_conn.accept_bi().await.unwrap();
    let mut abrupt_hdr = [0u8; 2];
    abrupt_recv.read_exact(&mut abrupt_hdr).await.unwrap();
    assert_eq!(abrupt_hdr, [MODE_AUDIO_OPUS, 0]);

    let (_abrupt_pcm_tx, abrupt_pcm_rx) = tokio::sync::mpsc::channel::<Vec<i16>>(16);
    let abrupt_enc_task = tokio::spawn(async move {
        encode_pcm_channel_to_quic_with_control(
            abrupt_pcm_rx,
            abrupt_send,
            OpusRuntimeControl::default(),
            false,
            None,
            None,
        )
        .await
    });
    // Send 1 frame so stream is flowing, read it on receiver, then stop receive side abruptly.
    _abrupt_pcm_tx
        .send(generate_stereo_sine_frames(440.0, 1, 10_000.0).pop().unwrap())
        .await
        .unwrap();
    let (first_seq, _) = read_opus_frame(&mut abrupt_recv).await.unwrap().unwrap();
    assert_eq!(first_seq, 0);
    abrupt_recv.stop(0u32.into()).unwrap();
    // Keep _abrupt_pcm_tx alive intentionally while awaiting task exit!
    let _ = tokio::time::timeout(Duration::from_secs(2), abrupt_enc_task)
        .await
        .expect("encode_pcm_channel_to_quic_with_control hung on thread.join() after stream stop");
    drop(_abrupt_pcm_tx);

    // Verify decode_quic_to_pcm_channel exits cleanly on peer stream finish.
    let (mut dec_send, _) = server_conn.open_bi().await.unwrap();
    write_audio_opus_header(&mut dec_send, false).await.unwrap();
    let (_, mut dec_recv) = client_conn.accept_bi().await.unwrap();
    let mut dec_hdr = [0u8; 2];
    dec_recv.read_exact(&mut dec_hdr).await.unwrap();
    let (dec_pcm_tx, _dec_pcm_rx) = tokio::sync::mpsc::channel::<Vec<i16>>(8);
    let dec_task = tokio::spawn(async move {
        decode_quic_to_pcm_channel(dec_recv, dec_pcm_tx).await
    });
    dec_send.finish().unwrap();
    let decoded_cnt = tokio::time::timeout(Duration::from_secs(2), dec_task)
        .await
        .expect("decode_quic_to_pcm_channel hung on thread.join() after finish")
        .unwrap()
        .unwrap();
    assert_eq!(decoded_cnt, 0);
}

#[tokio::test]
async fn test_e2e_lan_uncompressed_and_lz4_with_opus_audio_and_real_waypipe() {
    let waypipe_path = PathBuf::from("waypipe");
    let dir = TempDirGuard::new("qwp-lan-e2e");
    let certs = generate_keypair_files(dir.path(), "quic-waypipe-server").unwrap();

    // Case A: profile=Lan, compress="none", video=None (exact config from Witcher 3 repro)
    // Case B: profile=Lan, compress="lz4", video=None (recommended compression test)
    for compress_mode in ["none", "lz4"] {
        let comp_sock = dir.path().join(format!("local-wl-{compress_mode}"));
        let comp_listener = UnixListener::bind(&comp_sock).unwrap();

        let comp_task = tokio::spawn(async move {
            fn wl_msg(obj: u32, op: u16, body: &[u8]) -> Vec<u8> {
                let size = u16::try_from(8 + body.len()).unwrap();
                let mut out = Vec::with_capacity(size as usize);
                out.extend_from_slice(&obj.to_le_bytes());
                out.extend_from_slice(&op.to_le_bytes());
                out.extend_from_slice(&size.to_le_bytes());
                out.extend_from_slice(body);
                out
            }
            fn wl_global(reg_id: u32, name: u32, iface: &str, ver: u32) -> Vec<u8> {
                let mut body = Vec::new();
                body.extend_from_slice(&name.to_le_bytes());
                let s_len = u32::try_from(iface.len() + 1).unwrap();
                body.extend_from_slice(&s_len.to_le_bytes());
                body.extend_from_slice(iface.as_bytes());
                body.push(0);
                while body.len() % 4 != 0 {
                    body.push(0);
                }
                body.extend_from_slice(&ver.to_le_bytes());
                wl_msg(reg_id, 0, &body)
            }

            let (mut stream, _) = comp_listener.accept().await.unwrap();
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            let mut sync_count = 0u32;
            loop {
                let n = tokio::time::timeout(Duration::from_secs(10), stream.read(&mut tmp))
                    .await
                    .expect("compositor read timed out")
                    .unwrap();
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
                while buf.len() >= 8 {
                    let obj = u32::from_le_bytes(buf[0..4].try_into().unwrap());
                    let op = u16::from_le_bytes(buf[4..6].try_into().unwrap());
                    let sz = u16::from_le_bytes(buf[6..8].try_into().unwrap()) as usize;
                    if sz < 8 || buf.len() < sz {
                        break;
                    }
                    let body = buf[8..sz].to_vec();
                    buf.drain(..sz);

                    if obj == 1 && op == 1 {
                        let reg_id = u32::from_le_bytes(body[0..4].try_into().unwrap());
                        let mut reply = wl_global(reg_id, 1, "wl_compositor", 4);
                        reply.extend_from_slice(&wl_global(reg_id, 2, "wl_shm", 1));
                        stream.write_all(&reply).await.unwrap();
                    } else if obj == 1 && op == 0 {
                        let cb_id = u32::from_le_bytes(body[0..4].try_into().unwrap());
                        sync_count += 1;
                        let mut reply = wl_msg(cb_id, 0, &77u32.to_le_bytes());
                        reply.extend_from_slice(&wl_msg(1, 1, &cb_id.to_le_bytes()));
                        stream.write_all(&reply).await.unwrap();
                    }
                }
                if sync_count >= 5 {
                    break;
                }
            }
            assert_eq!(sync_count, 5, "expected all 5 Wayland sync round-trips");
            let mut sink = [0u8; 64];
            let _ = tokio::time::timeout(Duration::from_secs(2), stream.read(&mut sink)).await;
        });

        let (ready_tx, ready_rx) = oneshot::channel::<SocketAddr>();
        let srv_opts = ServerOpts {
            listen: "127.0.0.1:0".parse().unwrap(),
            cert: certs.server_cert.clone(),
            key: certs.server_key.clone(),
            client_ca: certs.client_cert.clone(),
            waypipe_bin: waypipe_path.clone(),
            socket_dir: dir.path().to_path_buf(),
        };
        let srv_task = tokio::spawn(async move {
            let _ = run_server_with_ready(srv_opts, Some(ready_tx)).await;
        });
        let server_addr = ready_rx.await.unwrap();

        // Simulate 1 MiB SHM multi-frame commits + rapid input/sync round-trips (4 consecutive frames).
        let app_script = r#"
import os, socket, struct, array

def pack_str(s):
    b = s.encode() + b"\x00"
    pad = (4 - (len(b) % 4)) % 4
    return struct.pack("<I", len(b)) + b + (b"\x00" * pad)

def wl_msg(obj, op, body=b""):
    return struct.pack("<IHH", obj, op, 8 + len(body)) + body

disp = os.environ["WAYLAND_DISPLAY"]
if not os.path.isabs(disp):
    disp = os.path.join(os.environ["XDG_RUNTIME_DIR"], disp)

s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.connect(disp)
s.settimeout(10.0)

def wait_done(target_cb):
    buf = b""
    while True:
        chunk = s.recv(4096)
        if not chunk:
            raise RuntimeError(f"EOF waiting for callback {target_cb}")
        buf += chunk
        off = 0
        while off + 8 <= len(buf):
            obj, op, sz = struct.unpack_from("<IHH", buf, off)
            if off + sz > len(buf):
                break
            if obj == target_cb and op == 0:
                return
            off += sz
        buf = buf[off:]

s.sendall(wl_msg(1, 1, struct.pack("<I", 2)) + wl_msg(1, 0, struct.pack("<I", 3)))
wait_done(3)

s.sendall(
    wl_msg(2, 0, struct.pack("<I", 1) + pack_str("wl_compositor") + struct.pack("<II", 4, 4))
    + wl_msg(2, 0, struct.pack("<I", 2) + pack_str("wl_shm") + struct.pack("<II", 1, 5))
    + wl_msg(4, 0, struct.pack("<I", 6))
)

fd = os.memfd_create("shm-lan-1m", 0)
size = 1024 * 1024
os.ftruncate(fd, size)
os.pwrite(fd, os.urandom(size), 0)
s.sendmsg(
    [wl_msg(5, 0, struct.pack("<II", 7, size))],
    [(socket.SOL_SOCKET, socket.SCM_RIGHTS, array.array("i", [fd]))],
)
s.sendall(wl_msg(7, 0, struct.pack("<IiiiiI", 8, 0, 512, 512, 2048, 0)))

for frame in range(4):
    os.pwrite(fd, os.urandom(768 * 1024), 0)
    cb_id = 9 + frame
    s.sendall(
        wl_msg(6, 1, struct.pack("<Iii", 8, 0, 0))
        + wl_msg(6, 2, struct.pack("<iiii", 0, 0, 512, 384))
        + wl_msg(6, 6)
        + wl_msg(1, 0, struct.pack("<I", cb_id))
    )
    wait_done(cb_id)

os.close(fd)
s.close()
"#;

        let cli_opts = ClientOpts {
            connect: server_addr,
            server_name: "quic-waypipe-server".to_string(),
            cert: certs.client_cert.clone(),
            key: certs.client_key.clone(),
            server_ca: certs.server_cert.clone(),
            waypipe_bin: waypipe_path.clone(),
            socket_dir: dir.path().to_path_buf(),
            profile: Some(ProfilePreset::Lan),
            compress: Some(compress_mode.to_string()),
            no_gpu: true,
            video: None,
            threads: None,
            display: Some(
                dir.path()
                    .join(format!("remote-wl-{compress_mode}"))
                    .to_string_lossy()
                    .into_owned(),
            ),
            single_stream: false,
            bulk_threshold_kb: None,
            audio: AudioMode::None,
            audio_mic: false,
            audio_bitrate_kbps: Some(128),
            xwayland: false,
            congestion: None,
            waypipe_debug: false,
            command: vec![
                "python3".to_string(),
                "-c".to_string(),
                app_script.to_string(),
            ],
            local_wayland_display: Some(comp_sock.to_string_lossy().into_owned()),
            local_pulse_server: None,
            local_pulse_cookie: None,
            diagnostics_ctx: None,
            force_reconfigure: false,
            confirm_dialog_bin_override: None,
        };

        let exit_code = tokio::time::timeout(Duration::from_secs(15), run_client(cli_opts))
            .await
            .unwrap_or_else(|_| panic!("LAN E2E ({compress_mode}) timed out"))
            .unwrap_or_else(|e| panic!("LAN E2E ({compress_mode}) failed: {e:#}"));
        assert_eq!(exit_code, 0, "LAN E2E ({compress_mode}) must exit 0");

        comp_task.await.unwrap();
        srv_task.abort();
    }
}

#[tokio::test]
async fn test_v2_zero_copy_streaming_8mb_frame_and_c2s_input_latency_under_saturation() {
    let dir = TempDirGuard::new("qwp-zc-8mb");
    let certs = generate_keypair_files(dir.path(), "quic-waypipe-server").unwrap();
    let lan_quic = NetworkProfile::from_preset(ProfilePreset::Lan).quic;
    assert_eq!(lan_quic.congestion, CongestionAlgorithm::Bbr);

    let server_cfg = build_server_config_with_settings(
        &certs.server_cert,
        &certs.server_key,
        &certs.client_cert,
        &lan_quic,
    )
    .unwrap();
    let client_cfg = build_client_config_with_settings(
        &certs.client_cert,
        &certs.client_key,
        &certs.server_cert,
        &lan_quic,
    )
    .unwrap();

    let server_ep = build_server_endpoint(server_cfg, "127.0.0.1:0".parse().unwrap()).unwrap();
    let server_addr = server_ep.local_addr().unwrap();
    let client_ep = build_client_endpoint("127.0.0.1:0".parse().unwrap(), client_cfg).unwrap();

    let (server_conn, client_conn) = tokio::join!(
        async { server_ep.accept().await.unwrap().await.unwrap() },
        async {
            client_ep
                .connect(server_addr, "quic-waypipe-server")
                .unwrap()
                .await
                .unwrap()
        }
    );

    let (srv_core, srv_pipe, cli_core, cli_pipe) =
        open_v2_pair(&server_conn, &client_conn).await;
    let (srv_uds_a, srv_uds_b) = UnixStream::pair().unwrap();
    let (cli_uds_a, cli_uds_b) = UnixStream::pair().unwrap();

    let srv_bridge = tokio::spawn(async move {
        bridge_uds_and_quic_v2(srv_uds_b, srv_core, srv_pipe, true)
            .await
            .unwrap()
    });
    let cli_bridge = tokio::spawn(async move {
        bridge_uds_and_quic_v2(cli_uds_a, cli_core, cli_pipe, false)
            .await
            .unwrap()
    });

    let (mut srv_uds_r, mut srv_uds_w) = srv_uds_a.into_split();
    let (mut cli_uds_r, mut cli_uds_w) = cli_uds_b.into_split();

    const FRAME_COUNT: usize = 8;
    const FRAME_WIRE_LEN: usize = 8 * 1024 * 1024;
    const FRAME_PAYLOAD_LEN: usize = FRAME_WIRE_LEN - 4;
    const INPUT_COUNT: usize = 100;

    let init_hdr = [0x8c, 0x0a, 0x01, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    let s2c_writer = tokio::spawn(async move {
        srv_uds_w.write_all(&init_hdr).await.unwrap();
        let mut frame_buf = vec![0u8; FRAME_WIRE_LEN];
        let raw_hdr = WmsgHeader::encode(FRAME_WIRE_LEN, WmsgType::BufferFill).to_le_bytes();
        frame_buf[0..4].copy_from_slice(&raw_hdr);
        for i in 0..FRAME_COUNT {
            let fill_byte = (i as u8).wrapping_add(1);
            frame_buf[4..].fill(fill_byte);
            srv_uds_w.write_all(&frame_buf).await.unwrap();
            let commit_pkt = make_packet(WmsgType::Protocol, format!("FRAME_COMMIT_{i}").as_bytes());
            srv_uds_w.write_all(&commit_pkt).await.unwrap();
        }
        srv_uds_w.shutdown().await.unwrap();
    });

    let c2s_start = std::time::Instant::now();
    let c2s_writer = tokio::spawn(async move {
        for i in 0..INPUT_COUNT {
            let pkt = make_packet(WmsgType::Protocol, format!("INPUT_EVENT_{i}").as_bytes());
            cli_uds_w.write_all(&pkt).await.unwrap();
        }
        cli_uds_w.shutdown().await.unwrap();
    });

    let s2c_reader = tokio::spawn(async move {
        let mut got_init = [0u8; SERVER_INIT_HEADER_LEN];
        cli_uds_r.read_exact(&mut got_init).await.unwrap();
        assert_eq!(got_init, init_hdr);
        for i in 0..FRAME_COUNT {
            let (hdr_fill, pkt_fill) = read_wmsg_packet(&mut cli_uds_r).await.unwrap().unwrap();
            assert_eq!(hdr_fill.msg_type, WmsgType::BufferFill);
            assert_eq!(hdr_fill.wire_len, FRAME_WIRE_LEN);
            let fill_byte = (i as u8).wrapping_add(1);
            assert_eq!(pkt_fill.len(), FRAME_WIRE_LEN);
            assert!(
                pkt_fill[4..].iter().all(|&b| b == fill_byte),
                "8 MiB frame #{i} byte corruption detected ({} payload bytes)",
                FRAME_PAYLOAD_LEN
            );

            let (hdr_commit, pkt_commit) = read_wmsg_packet(&mut cli_uds_r).await.unwrap().unwrap();
            assert_eq!(hdr_commit.msg_type, WmsgType::Protocol);
            assert_eq!(
                pkt_commit.as_ref(),
                make_packet(WmsgType::Protocol, format!("FRAME_COMMIT_{i}").as_bytes()).as_slice()
            );
        }
        assert!(read_wmsg_packet(&mut cli_uds_r).await.unwrap().is_none());
    });

    let c2s_reader = tokio::spawn(async move {
        for i in 0..INPUT_COUNT {
            let (hdr, pkt) = read_wmsg_packet(&mut srv_uds_r).await.unwrap().unwrap();
            assert_eq!(hdr.msg_type, WmsgType::Protocol);
            assert_eq!(
                pkt.as_ref(),
                make_packet(WmsgType::Protocol, format!("INPUT_EVENT_{i}").as_bytes()).as_slice()
            );
        }
        assert!(read_wmsg_packet(&mut srv_uds_r).await.unwrap().is_none());
        c2s_start.elapsed()
    });

    let c2s_elapsed = tokio::time::timeout(Duration::from_secs(5), c2s_reader)
        .await
        .expect("C2S input packets stalled under 64 MiB S2C streaming saturation")
        .unwrap();
    assert!(
        c2s_elapsed < Duration::from_secs(5),
        "C2S input burst took too long: {c2s_elapsed:?}"
    );

    tokio::time::timeout(Duration::from_secs(10), s2c_reader)
        .await
        .expect("S2C 8x8MiB zero-copy stream timed out")
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        s2c_writer.await.unwrap();
        c2s_writer.await.unwrap();
        let srv_stats = srv_bridge.await.unwrap();
        let cli_stats = cli_bridge.await.unwrap();
        assert_eq!(srv_stats.outbound[0].pkts, (FRAME_COUNT * 2) as u64);
        assert_eq!(cli_stats.inbound, srv_stats.outbound);
    })
    .await
    .unwrap();
}

#[test]
fn test_udp_socket_buffer_tuning_and_profile_defaults() {
    let udp = bind_tuned_udp_socket("127.0.0.1:0".parse().unwrap()).unwrap();
    let (rcv_buf, snd_buf) = query_udp_buffer_sizes(&udp).unwrap();
    assert_eq!(TARGET_UDP_SOCKET_BUF_BYTES, 4 * 1024 * 1024);
    assert!(
        rcv_buf >= 256 * 1024 && snd_buf >= 256 * 1024,
        "expected tuned UDP buffers >= 256 KiB (above 208 KiB default), got rcv={rcv_buf}, snd={snd_buf}"
    );
}

#[tokio::test]
async fn test_control_msg_reader_cancel_safe_across_select() {
    let dir = TempDirGuard::new("qwp-ctrl-cancel-safe");
    let (_srv_ep, _cli_ep, server_conn, client_conn) = setup_quic_pair(&dir).await;

    let expected_msgs = vec![
        ControlMsg::Ping(1),
        ControlMsg::Pong(2),
        ControlMsg::VideoErrorDetected {
            side: VideoErrorSide::Server,
            kind: VideoErrorKind::ImageSizeTooSmall,
            detail: "Stream image size 64x64 is too small (< 128x128)".to_string(),
        },
        ControlMsg::SessionExit { code: 42 },
    ];

    // Capture exact wire framing via `write_control_msg` on a helper stream so we can
    // drip-feed bytes one at a time onto the test stream without extra test dependencies.
    let (mut cap_send, _) = server_conn.open_bi().await.unwrap();
    let (_, mut cap_recv) = client_conn.accept_bi().await.unwrap();
    for m in &expected_msgs {
        write_control_msg(&mut cap_send, m).await.unwrap();
    }
    cap_send.finish().unwrap();
    let wire_bytes = cap_recv.read_to_end(64 * 1024).await.unwrap();
    assert!(!wire_bytes.is_empty());

    let (mut send, _) = server_conn.open_bi().await.unwrap();
    let writer = tokio::spawn(async move {
        for (idx, chunk) in wire_bytes.chunks(1).enumerate() {
            send.write_all(chunk).await.unwrap();
            if idx % 4 == 0 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        }
        send.finish().unwrap();
    });

    let (_, mut recv) = client_conn.accept_bi().await.unwrap();
    let mut reader = ControlMsgReader::new();
    let mut tick = tokio::time::interval(Duration::from_millis(1));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    let mut received = Vec::new();
    let mut cancel_ticks: u64 = 0;
    let mut eof_seen = false;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            tokio::select! {
                res = reader.read_next(&mut recv) => {
                    match res.unwrap() {
                        Some(msg) => received.push(msg),
                        None => {
                            eof_seen = true;
                            break;
                        }
                    }
                }
                _ = tick.tick() => {
                    cancel_ticks += 1;
                }
            }
        }
    })
    .await
    .expect("ControlMsgReader select loop timed out");

    writer.await.unwrap();
    assert!(
        cancel_ticks > 0,
        "expected timer branch to cancel ControlMsgReader::read_next multiple times"
    );
    assert!(eof_seen, "expected clean EOF None after all messages");
    assert_eq!(received.len(), 4);
    assert!(matches!(received[0], ControlMsg::Ping(1)));
    assert!(matches!(received[1], ControlMsg::Pong(2)));
    assert!(matches!(
        received[2],
        ControlMsg::VideoErrorDetected {
            side: VideoErrorSide::Server,
            kind: VideoErrorKind::ImageSizeTooSmall,
            ..
        }
    ));
    assert!(matches!(received[3], ControlMsg::SessionExit { code: 42 }));
}

#[tokio::test]
async fn test_opus_datagram_bidirectional_fec_plc_and_ooo_discard() {
    let dir = TempDirGuard::new("qwp-opus-dgram");

    // Part A: Bidirectional MODE_AUDIO_OPUS_DGRAM speaker + mic streaming.
    {
        let (_srv_ep, _cli_ep, server_conn, client_conn) = setup_quic_pair(&dir).await;
        assert!(
            server_conn.max_datagram_size().is_some_and(|m| m >= 512),
            "expected server QUIC datagram support >= 512 bytes"
        );
        assert!(
            client_conn.max_datagram_size().is_some_and(|m| m >= 512),
            "expected client QUIC datagram support >= 512 bytes"
        );

        let (mut srv_send, srv_recv) = server_conn.open_bi().await.unwrap();
        write_audio_opus_dgram_header(&mut srv_send, true)
            .await
            .unwrap();

        let (cli_send, mut cli_recv) = client_conn.accept_bi().await.unwrap();
        let mut hdr = [0u8; 2];
        tokio::io::AsyncReadExt::read_exact(&mut cli_recv, &mut hdr)
            .await
            .unwrap();
        assert_eq!(hdr, [MODE_AUDIO_OPUS_DGRAM, 1]);

        let srv_spk_in = DropOldestQueue::new(32);
        let cli_spk_out = DropOldestQueue::new(32);
        let cli_mic_in = DropOldestQueue::new(32);
        let srv_mic_out = DropOldestQueue::new(32);

        let enc_spk = tokio::spawn({
            let conn = server_conn.clone();
            let q = Arc::clone(&srv_spk_in);
            async move {
                encode_pcm_queue_to_datagrams_with_control(
                    conn,
                    srv_send,
                    OPUS_DGRAM_DIR_SPEAKER,
                    q,
                    OpusRuntimeControl::default(),
                    false,
                    None,
                )
                .await
            }
        });
        let dec_spk = tokio::spawn({
            let conn = client_conn.clone();
            let q = Arc::clone(&cli_spk_out);
            async move {
                decode_datagrams_to_pcm_queue(conn, cli_recv, OPUS_DGRAM_DIR_SPEAKER, q).await
            }
        });
        let enc_mic = tokio::spawn({
            let conn = client_conn.clone();
            let q = Arc::clone(&cli_mic_in);
            async move {
                encode_pcm_queue_to_datagrams_with_control(
                    conn,
                    cli_send,
                    OPUS_DGRAM_DIR_MIC,
                    q,
                    OpusRuntimeControl::default(),
                    true,
                    None,
                )
                .await
            }
        });
        let dec_mic = tokio::spawn({
            let conn = server_conn.clone();
            let q = Arc::clone(&srv_mic_out);
            async move {
                decode_datagrams_to_pcm_queue(conn, srv_recv, OPUS_DGRAM_DIR_MIC, q).await
            }
        });

        let spk_frames = generate_stereo_sine_frames(440.0, 12, 12_000.0);
        let mic_frames = generate_stereo_sine_frames(880.0, 12, 10_000.0);
        for (sf, mf) in spk_frames.into_iter().zip(mic_frames.into_iter()) {
            srv_spk_in.push_drop_oldest(sf).unwrap();
            cli_mic_in.push_drop_oldest(mf).unwrap();
            tokio::time::sleep(Duration::from_millis(3)).await;
        }

        let mut spk_decoded = Vec::new();
        let mut mic_decoded = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), async {
            while spk_decoded.len() < 10 || mic_decoded.len() < 10 {
                if spk_decoded.len() < 10 {
                    if let Some(frame) = cli_spk_out.pop().await {
                        spk_decoded.push(frame);
                    } else {
                        break;
                    }
                }
                if mic_decoded.len() < 10 {
                    if let Some(frame) = srv_mic_out.pop().await {
                        mic_decoded.push(frame);
                    } else {
                        break;
                    }
                }
            }
        })
        .await
        .expect("timed out waiting for bidirectional Opus datagrams");

        assert!(
            spk_decoded.len() >= 10 && mic_decoded.len() >= 10,
            "expected >= 10 decoded frames in both directions, got spk={} mic={}",
            spk_decoded.len(),
            mic_decoded.len()
        );
        assert!(
            frame_rms(spk_decoded.last().unwrap()) > 500.0,
            "decoded speaker datagram should carry audio energy"
        );
        assert!(
            frame_rms(mic_decoded.last().unwrap()) > 500.0,
            "decoded mic datagram should carry audio energy"
        );

        // Drain any remaining buffered frames gently then close input queues so lifecycle ends cleanly.
        srv_spk_in.close();
        cli_mic_in.close();

        let (es, ds, em, dm) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(enc_spk, dec_spk, enc_mic, dec_mic)
        })
        .await
        .expect("Opus datagram tasks did not finish cleanly after queue close");
        assert!(es.unwrap().unwrap() >= 10);
        assert!(ds.unwrap().unwrap() >= 10);
        assert!(em.unwrap().unwrap() >= 10);
        assert!(dm.unwrap().unwrap() >= 10);
    }

    // Part B: Direct datagram injection testing Inband FEC, PLC, and out-of-order discard.
    {
        let (_srv_ep, _cli_ep, server_conn, client_conn) = setup_quic_pair(&dir).await;
        let (mut lc_send, _) = server_conn.open_bi().await.unwrap();
        let (_, lc_recv) = client_conn.accept_bi().await.unwrap();

        let src_frames = generate_stereo_sine_frames(440.0, 7, 12_000.0);
        let mut enc = OpusEncoderState::new(64, true).unwrap();
        enc.apply_runtime_control(OpusRuntimeControl {
            bitrate_kbps: 64,
            packet_loss_perc: 15,
            dtx: false,
        })
        .unwrap();
        let packets: Vec<Vec<u8>> = src_frames
            .iter()
            .map(|f| enc.encode_frame(f).unwrap())
            .collect();

        let out_q = DropOldestQueue::new(32);
        let dec_task = tokio::spawn({
            let conn = client_conn.clone();
            let q = Arc::clone(&out_q);
            async move {
                decode_datagrams_to_pcm_queue(conn, lc_recv, OPUS_DGRAM_DIR_SPEAKER, q).await
            }
        });

        // Send seqs: 0, 1, 3 (gap=1 -> FEC/PLC for 2), 2 (stale -> discarded), 6 (gap=2 -> PLC for 4 + FEC/PLC for 5).
        for seq in [0u64, 1, 3, 2, 6] {
            let pkt = &packets[seq as usize];
            let mut dgram = BytesMut::with_capacity(9 + pkt.len());
            dgram.put_u8(OPUS_DGRAM_DIR_SPEAKER);
            dgram.put_slice(&seq.to_le_bytes());
            dgram.put_slice(pkt);
            server_conn.send_datagram(dgram.freeze()).unwrap();
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        let mut out_frames = Vec::with_capacity(7);
        tokio::time::timeout(Duration::from_secs(5), async {
            while out_frames.len() < 7 {
                let pcm = out_q.pop().await.expect("out_q closed unexpectedly early");
                assert_eq!(pcm.len(), OPUS_FRAME_PCM_SAMPLES);
                out_frames.push(pcm);
            }
        })
        .await
        .expect("timed out waiting for 7 decoded + FEC/PLC PCM frames");

        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            out_q.try_pop().is_none(),
            "stale out-of-order seq=2 must be discarded without producing an 8th frame"
        );
        assert!(
            frame_rms(&out_frames[2]) > 50.0
                && frame_rms(&out_frames[4]) > 50.0
                && frame_rms(&out_frames[5]) > 50.0
                && frame_rms(&out_frames[6]) > 500.0,
            "expected synthesized FEC/PLC and decoded frames to carry waveform energy"
        );

        // Close lifecycle stream only AFTER all datagram outputs have arrived.
        lc_send.finish().unwrap();
        let total_decoded = tokio::time::timeout(Duration::from_secs(5), dec_task)
            .await
            .expect("decoder task hung after lifecycle stream finish")
            .unwrap()
            .unwrap();
        assert_eq!(total_decoded, 7);
    }
}

#[tokio::test]
async fn test_no_gpu_video_default_suppressed_but_explicit_preserved() {
    let dir = TempDirGuard::new("qwp-nogpu-video");
    let certs = generate_keypair_files(dir.path(), "quic-waypipe-server").unwrap();
    let comp_sock = dir.path().join("dummy-wayland-0");
    let _comp_listener = UnixListener::bind(&comp_sock).unwrap();

    for (case_name, profile, explicit_video) in [
        ("case1_suppressed", ProfilePreset::Wan, None),
        (
            "case2_explicit",
            ProfilePreset::Slow,
            Some("h264,swenc,bpf=60000".to_string()),
        ),
    ] {
        let client_log = dir.path().join(format!("{case_name}-client.log"));
        let server_log = dir.path().join(format!("{case_name}-server.log"));
        let mock_waypipe = dir.path().join(format!("{case_name}-mock-waypipe.py"));
        make_executable_script(
            &mock_waypipe,
            &format!(
                r#"#!/usr/bin/env python3
import os, socket, sys, time

args = sys.argv[1:]
line = " ".join(args)
if "client" in args:
    with open({client_log:?}, "w") as f:
        f.write(line)
        f.flush()
    idx = args.index("-s")
    sock_path = args[idx + 1]
    if os.path.exists(sock_path):
        os.unlink(sock_path)
    srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    srv.bind(sock_path)
    srv.listen(1)
    time.sleep(30)
elif "server" in args:
    with open({server_log:?}, "w") as f:
        f.write(line)
        f.flush()
    sys.exit(0)
"#,
                client_log = client_log.to_string_lossy().as_ref(),
                server_log = server_log.to_string_lossy().as_ref(),
            ),
        );

        let (ready_tx, ready_rx) = oneshot::channel::<SocketAddr>();
        let srv_opts = ServerOpts {
            listen: "127.0.0.1:0".parse().unwrap(),
            cert: certs.server_cert.clone(),
            key: certs.server_key.clone(),
            client_ca: certs.client_cert.clone(),
            waypipe_bin: mock_waypipe.clone(),
            socket_dir: dir.path().to_path_buf(),
        };
        let srv_task = tokio::spawn(async move {
            let _ = run_server_with_ready(srv_opts, Some(ready_tx)).await;
        });
        let server_addr = ready_rx.await.unwrap();

        let cli_opts = ClientOpts {
            connect: server_addr,
            server_name: "quic-waypipe-server".to_string(),
            cert: certs.client_cert.clone(),
            key: certs.client_key.clone(),
            server_ca: certs.server_cert.clone(),
            waypipe_bin: mock_waypipe,
            socket_dir: dir.path().to_path_buf(),
            profile: Some(profile),
            compress: None,
            no_gpu: true,
            video: explicit_video.clone(),
            threads: None,
            display: None,
            single_stream: false,
            bulk_threshold_kb: None,
            audio: AudioMode::None,
            audio_mic: false,
            audio_bitrate_kbps: None,
            xwayland: false,
            congestion: None,
            waypipe_debug: false,
            command: vec!["dummy-app".to_string()],
            local_wayland_display: Some(comp_sock.to_string_lossy().into_owned()),
            local_pulse_server: None,
            local_pulse_cookie: None,
            diagnostics_ctx: None,
            force_reconfigure: false,
            confirm_dialog_bin_override: None,
        };

        let exit_code = tokio::time::timeout(Duration::from_secs(10), run_client(cli_opts))
            .await
            .unwrap_or_else(|_| panic!("{case_name} run_client timed out"))
            .unwrap_or_else(|e| panic!("{case_name} run_client failed: {e:#}"));
        assert_eq!(exit_code, 0, "{case_name} must exit 0");
        srv_task.abort();

        let cli_args = std::fs::read_to_string(&client_log).unwrap();
        let srv_args = std::fs::read_to_string(&server_log).unwrap();
        assert!(
            cli_args.contains("--no-gpu") && srv_args.contains("--no-gpu"),
            "{case_name}: expected --no-gpu in both client ({cli_args}) and server ({srv_args})"
        );
        assert!(
            cli_args.contains("--threads 3") && srv_args.contains("--threads 3"),
            "{case_name}: expected --threads 3 in both client ({cli_args}) and server ({srv_args})"
        );

        match explicit_video {
            None => {
                assert!(
                    !cli_args.contains("--video") && !srv_args.contains("--video"),
                    "{case_name}: preset default --video must be suppressed under --no-gpu (cli={cli_args}, srv={srv_args})"
                );
            }
            Some(ref vid) => {
                let expected_flag = format!("--video {vid}");
                assert!(
                    cli_args.contains(&expected_flag) && srv_args.contains(&expected_flag),
                    "{case_name}: explicit {expected_flag} must be preserved under --no-gpu (cli={cli_args}, srv={srv_args})"
                );
                assert!(
                    cli_args.contains("-c zstd=3") && srv_args.contains("-c zstd=3"),
                    "{case_name}: expected -c zstd=3 for Slow profile (cli={cli_args}, srv={srv_args})"
                );
            }
        }
    }
}

#[tokio::test]
async fn test_bridge_v2_large_pipe_chunk_streaming_and_priority_cap() {
    let dir = TempDirGuard::new("qwp-pipe-3mb");
    let (_srv_ep, _cli_ep, server_conn, client_conn) =
        setup_quic_pair_with_profile(&dir, ProfilePreset::Lan).await;
    let (srv_core, srv_pipe, cli_core, cli_pipe) =
        open_v2_pair(&server_conn, &client_conn).await;

    let (mut srv_uds_a, srv_uds_b) = UnixStream::pair().unwrap();
    let (cli_uds_a, mut cli_uds_b) = UnixStream::pair().unwrap();

    let srv_bridge = tokio::spawn(async move {
        bridge_uds_and_quic_v2(srv_uds_b, srv_core, srv_pipe, true)
            .await
            .unwrap()
    });
    let cli_bridge = tokio::spawn(async move {
        bridge_uds_and_quic_v2(cli_uds_a, cli_core, cli_pipe, false)
            .await
            .unwrap()
    });

    let init_hdr = [0x8c, 0x0a, 0x01, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    let pkt_open_pipe = make_packet(WmsgType::OpenIRPipe, &1u32.to_le_bytes());

    let mut expected_protocols: Vec<Vec<u8>> = Vec::with_capacity(80);
    for i in 0..40usize {
        expected_protocols.push(make_packet(
            WmsgType::Protocol,
            format!("PROTO_BEFORE_{i:02}").as_bytes(),
        ));
    }

    let pipe_payload: Vec<u8> = (0..(3 * 1024 * 1024 - 4))
        .map(|idx| (idx % 251) as u8)
        .collect();
    let pkt_pipe_3mb = make_packet(WmsgType::PipeTransfer, &pipe_payload);
    assert_eq!(pkt_pipe_3mb.len(), 3 * 1024 * 1024);

    for i in 0..40usize {
        let mut payload = vec![((i * 17) & 0xff) as u8; 4096];
        let tag = format!("PROTO_AFTER_{i:02}_");
        payload[..tag.len()].copy_from_slice(tag.as_bytes());
        expected_protocols.push(make_packet(WmsgType::Protocol, &payload));
    }

    let pkt_close = make_packet(WmsgType::Close, &1u32.to_le_bytes());
    let pkt_after_close = make_packet(WmsgType::OpenFile, b"AFTER_CLOSE");

    let expected_pipe_clone = pkt_pipe_3mb.clone();
    let expected_protos_clone = expected_protocols.clone();
    let write_task = tokio::spawn(async move {
        srv_uds_a.write_all(&init_hdr).await.unwrap();
        srv_uds_a.write_all(&pkt_open_pipe).await.unwrap();
        for p in &expected_protos_clone[..40] {
            srv_uds_a.write_all(p).await.unwrap();
        }
        srv_uds_a.write_all(&pkt_pipe_3mb).await.unwrap();
        for p in &expected_protos_clone[40..] {
            srv_uds_a.write_all(p).await.unwrap();
        }
        srv_uds_a.write_all(&pkt_close).await.unwrap();
        srv_uds_a.write_all(&pkt_after_close).await.unwrap();
        srv_uds_a.shutdown().await.unwrap();
    });

    let mut got_init = [0u8; SERVER_INIT_HEADER_LEN];
    tokio::time::timeout(Duration::from_secs(10), cli_uds_b.read_exact(&mut got_init))
        .await
        .expect("timed out reading init header")
        .unwrap();
    assert_eq!(got_init, init_hdr);

    let mut received: Vec<(WmsgType, Bytes)> = Vec::with_capacity(84);
    tokio::time::timeout(Duration::from_secs(10), async {
        while let Some((hdr, pkt)) = read_wmsg_packet(&mut cli_uds_b).await.unwrap() {
            received.push((hdr.msg_type, pkt));
        }
    })
    .await
    .expect("timed out reading 3 MiB PipeTransfer + Protocol burst packets");

    assert_eq!(received.len(), 84);

    let idx_open_pipe = received
        .iter()
        .position(|(t, _)| *t == WmsgType::OpenIRPipe)
        .expect("missing OpenIRPipe");
    let idx_pipe = received
        .iter()
        .position(|(t, _)| *t == WmsgType::PipeTransfer)
        .expect("missing 3 MiB PipeTransfer");
    let idx_close = received
        .iter()
        .position(|(t, _)| *t == WmsgType::Close)
        .expect("missing Close barrier");
    let idx_after_close = received
        .iter()
        .position(|(t, _)| *t == WmsgType::OpenFile)
        .expect("missing OpenFile");

    assert!(
        idx_open_pipe < idx_pipe,
        "OpenIRPipe ({idx_open_pipe}) must arrive before PipeTransfer ({idx_pipe})"
    );
    assert!(
        idx_pipe < idx_close,
        "3 MiB PipeTransfer ({idx_pipe}) must finish before Close ({idx_close})"
    );
    assert!(
        idx_close < idx_after_close,
        "Close ({idx_close}) must arrive before OpenFile ({idx_after_close})"
    );
    assert_eq!(
        received[idx_pipe].1.as_ref(),
        expected_pipe_clone.as_slice(),
        "3 MiB PipeTransfer packet corrupted or interleaved"
    );

    let got_protocols: Vec<&[u8]> = received
        .iter()
        .filter(|(t, _)| *t == WmsgType::Protocol)
        .map(|(_, p)| p.as_ref())
        .collect();
    assert_eq!(got_protocols.len(), 80);
    for (idx, (got, exp)) in got_protocols
        .iter()
        .zip(expected_protocols.iter())
        .enumerate()
    {
        assert_eq!(
            *got,
            exp.as_slice(),
            "Protocol packet #{idx} mismatch or out-of-order within Lane0"
        );
    }

    cli_uds_b.shutdown().await.unwrap();
    drop(cli_uds_b);
    tokio::time::timeout(Duration::from_secs(5), write_task)
        .await
        .unwrap()
        .unwrap();
    let srv_stats = tokio::time::timeout(Duration::from_secs(10), srv_bridge)
        .await
        .unwrap()
        .unwrap();
    let cli_stats = tokio::time::timeout(Duration::from_secs(10), cli_bridge)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(srv_stats.outbound[0].pkts, 83);
    assert_eq!(srv_stats.outbound[2].pkts, 1);
    assert_eq!(cli_stats.inbound, srv_stats.outbound);
}

#[tokio::test]
async fn test_bridge_v2_video_and_buffer_stats_and_inactive_video_warning() {
    let dir = TempDirGuard::new("qwp-vid-warn");
    let (_srv_ep, _cli_ep, server_conn, client_conn) =
        setup_quic_pair_with_profile(&dir, ProfilePreset::Lan).await;

    let init_hdr = [0x8c, 0x0a, 0x01, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];

    // Case A: video_expected=true and video packets flow -> video counters increment and warning stays false.
    {
        let (srv_core, srv_pipe, cli_core, cli_pipe) =
            open_v2_pair(&server_conn, &client_conn).await;
        let (mut srv_uds_a, srv_uds_b) = UnixStream::pair().unwrap();
        let (cli_uds_a, mut cli_uds_b) = UnixStream::pair().unwrap();
        let (vid_tx, mut vid_rx) = tokio::sync::mpsc::channel::<u64>(4);

        let srv_bridge = tokio::spawn(async move {
            bridge_uds_and_quic_v2_with_options(
                srv_uds_b,
                srv_core,
                srv_pipe,
                true,
                1,
                Arc::new(AtomicUsize::new(DEFAULT_BULK_THRESHOLD_BYTES)),
                None,
                BridgeV2Options {
                    video_expected: true,
                    video_inactive_tx: Some(vid_tx),
                },
            )
            .await
            .unwrap()
        });
        let cli_bridge = tokio::spawn(async move {
            bridge_uds_and_quic_v2(cli_uds_a, cli_core, cli_pipe, false)
                .await
                .unwrap()
        });

        let pkt_vid_open = make_packet(WmsgType::OpenDMAVidSrcV2, &[1u8; 32]);
        let pkt_vid_data = make_packet(WmsgType::SendDMAVidPacket, &[2u8; 4096]);
        let pkt_buf_small = make_packet(WmsgType::BufferDiff, &[3u8; 1024]);
        let expected_vid_bytes = (pkt_vid_open.len() + pkt_vid_data.len()) as u64;
        let expected_buf_bytes = pkt_buf_small.len() as u64;

        let write_task = tokio::spawn(async move {
            srv_uds_a.write_all(&init_hdr).await.unwrap();
            srv_uds_a.write_all(&pkt_vid_open).await.unwrap();
            srv_uds_a.write_all(&pkt_vid_data).await.unwrap();
            srv_uds_a.write_all(&pkt_buf_small).await.unwrap();
            srv_uds_a.shutdown().await.unwrap();
        });

        let mut got_init = [0u8; SERVER_INIT_HEADER_LEN];
        cli_uds_b.read_exact(&mut got_init).await.unwrap();
        assert_eq!(got_init, init_hdr);
        let mut count = 0usize;
        while let Some((_hdr, _pkt)) = read_wmsg_packet(&mut cli_uds_b).await.unwrap() {
            count += 1;
        }
        assert_eq!(count, 3);
        cli_uds_b.shutdown().await.unwrap();
        drop(cli_uds_b);

        write_task.await.unwrap();
        let srv_stats = srv_bridge.await.unwrap();
        let _cli_stats = cli_bridge.await.unwrap();
        assert_eq!(srv_stats.outbound_video.pkts, 2);
        assert_eq!(srv_stats.outbound_video.bytes, expected_vid_bytes);
        assert_eq!(srv_stats.outbound_buffer.pkts, 1);
        assert_eq!(srv_stats.outbound_buffer.bytes, expected_buf_bytes);
        assert!(!srv_stats.warned_video_inactive);
        assert!(vid_rx.try_recv().is_err());
    }

    // Case B: video_expected=true, 0 video packets, >= 8 MiB BufferDiff -> warned_video_inactive=true.
    // Case C: video_expected=false, >= 8 MiB BufferDiff -> warned_video_inactive=false.
    for (video_expected, expect_warn) in [(true, true), (false, false)] {
        let (srv_core, srv_pipe, cli_core, cli_pipe) =
            open_v2_pair(&server_conn, &client_conn).await;
        let (mut srv_uds_a, srv_uds_b) = UnixStream::pair().unwrap();
        let (cli_uds_a, mut cli_uds_b) = UnixStream::pair().unwrap();
        let (vid_tx, mut vid_rx) = tokio::sync::mpsc::channel::<u64>(4);

        let srv_bridge = tokio::spawn(async move {
            bridge_uds_and_quic_v2_with_options(
                srv_uds_b,
                srv_core,
                srv_pipe,
                true,
                2,
                Arc::new(AtomicUsize::new(DEFAULT_BULK_THRESHOLD_BYTES)),
                None,
                BridgeV2Options {
                    video_expected,
                    video_inactive_tx: Some(vid_tx),
                },
            )
            .await
            .unwrap()
        });
        let cli_bridge = tokio::spawn(async move {
            bridge_uds_and_quic_v2(cli_uds_a, cli_core, cli_pipe, false)
                .await
                .unwrap()
        });

        let payload = vec![0x5a; 1024 * 1024 - 4];
        let pkt_buf_1mb = make_packet(WmsgType::BufferDiff, &payload);
        assert_eq!(pkt_buf_1mb.len(), 1024 * 1024);

        let write_task = tokio::spawn(async move {
            srv_uds_a.write_all(&init_hdr).await.unwrap();
            for _ in 0..9 {
                srv_uds_a.write_all(&pkt_buf_1mb).await.unwrap();
            }
            srv_uds_a.shutdown().await.unwrap();
        });

        let mut got_init = [0u8; SERVER_INIT_HEADER_LEN];
        cli_uds_b.read_exact(&mut got_init).await.unwrap();
        let mut count = 0usize;
        while let Some((_hdr, _pkt)) = read_wmsg_packet(&mut cli_uds_b).await.unwrap() {
            count += 1;
        }
        assert_eq!(count, 9);
        cli_uds_b.shutdown().await.unwrap();
        drop(cli_uds_b);

        write_task.await.unwrap();
        let srv_stats = srv_bridge.await.unwrap();
        let _cli_stats = cli_bridge.await.unwrap();
        assert_eq!(srv_stats.outbound_video.pkts, 0);
        assert_eq!(srv_stats.outbound_buffer.pkts, 9);
        assert!(srv_stats.outbound_buffer.bytes >= VIDEO_INACTIVE_WARN_BUFFER_BYTES);
        assert_eq!(srv_stats.warned_video_inactive, expect_warn);
        if expect_warn {
            let reported = vid_rx
                .try_recv()
                .expect("expected video_inactive_tx notification");
            assert!(reported >= VIDEO_INACTIVE_WARN_BUFFER_BYTES);
        } else {
            assert!(vid_rx.try_recv().is_err());
        }
    }
}

#[tokio::test]
async fn test_client_overrides_server_transport_profile_and_skips_redundant_reconnect() {
    let dir = TempDirGuard::new("qwp-srv-reconf");
    let certs = generate_keypair_files(dir.path(), "quic-waypipe-server").unwrap();

    let comp_sock = dir.path().join("local-wayland-reconf");
    let comp_listener = UnixListener::bind(&comp_sock).unwrap();
    let comp_task = tokio::spawn(async move {
        let (mut stream, _) = comp_listener.accept().await.unwrap();
        let mut seen = Vec::new();
        let mut buf = [0u8; 256];
        loop {
            let n = stream.read(&mut buf).await.unwrap();
            if n == 0 {
                break;
            }
            seen.extend_from_slice(&buf[..n]);
            if seen.windows(12).any(|w| w == [1, 0, 0, 0, 0, 0, 12, 0, 3, 0, 0, 0]) {
                let mut reply = Vec::new();
                reply.extend_from_slice(&3u32.to_le_bytes());
                reply.extend_from_slice(&0u16.to_le_bytes());
                reply.extend_from_slice(&12u16.to_le_bytes());
                reply.extend_from_slice(&77u32.to_le_bytes());
                reply.extend_from_slice(&1u32.to_le_bytes());
                reply.extend_from_slice(&1u16.to_le_bytes());
                reply.extend_from_slice(&12u16.to_le_bytes());
                reply.extend_from_slice(&3u32.to_le_bytes());
                stream.write_all(&reply).await.unwrap();
                break;
            }
        }
        let mut sink = [0u8; 64];
        let _ = tokio::time::timeout(Duration::from_secs(2), stream.read(&mut sink)).await;
    });

    let (ready_tx, ready_rx) = oneshot::channel::<SocketAddr>();
    let srv_opts = ServerOpts {
        listen: "127.0.0.1:0".parse().unwrap(),
        cert: certs.server_cert.clone(),
        key: certs.server_key.clone(),
        client_ca: certs.client_cert.clone(),
        waypipe_bin: PathBuf::from("waypipe"),
        socket_dir: dir.path().to_path_buf(),
    };
    let srv_task = tokio::spawn(async move {
        let _ = run_server_with_ready(srv_opts, Some(ready_tx)).await;
    });
    let server_addr = ready_rx.await.unwrap();

    // Helper closure-style block via local Endpoint to test ConfigureServerTransport directly.
    let cli_cfg = build_client_config_with_settings(
        &certs.client_cert,
        &certs.client_key,
        &certs.server_cert,
        &NetworkProfile::from_preset(ProfilePreset::Wan).quic,
    )
    .unwrap();
    let ep = build_client_endpoint("127.0.0.1:0".parse().unwrap(), cli_cfg).unwrap();

    // 1. Server starts at default (Wan, Bbr) -> matching request needs no reconnect.
    {
        let conn = ep
            .connect(server_addr, "quic-waypipe-server")
            .unwrap()
            .await
            .unwrap();
        let (mut s, mut r) = conn.open_bi().await.unwrap();
        write_control_msg(
            &mut s,
            &ControlMsg::ConfigureServerTransport {
                profile: ProfilePreset::Wan,
                congestion: CongestionAlgorithm::Bbr,
                force_reset_sessions: true,
            },
        )
        .await
        .unwrap();
        match read_control_msg(&mut r).await.unwrap() {
            Some(ControlMsg::ConfigureServerTransportAck {
                reconnect_required,
                applied_profile,
                applied_congestion,
                reset_sessions_count,
                ..
            }) => {
                assert!(!reconnect_required);
                assert_eq!(applied_profile, ProfilePreset::Wan);
                assert_eq!(applied_congestion, CongestionAlgorithm::Bbr);
                assert_eq!(reset_sessions_count, 0);
            }
            other => panic!("expected ConfigureServerTransportAck, got {other:?}"),
        }
        conn.close(0u32.into(), b"done");
    }

    // 2. Switching to (Lan, Cubic) updates ServerConfig and requests reconnect.
    {
        let conn = ep
            .connect(server_addr, "quic-waypipe-server")
            .unwrap()
            .await
            .unwrap();
        let (mut s, mut r) = conn.open_bi().await.unwrap();
        write_control_msg(
            &mut s,
            &ControlMsg::ConfigureServerTransport {
                profile: ProfilePreset::Lan,
                congestion: CongestionAlgorithm::Cubic,
                force_reset_sessions: true,
            },
        )
        .await
        .unwrap();
        match read_control_msg(&mut r).await.unwrap() {
            Some(ControlMsg::ConfigureServerTransportAck {
                reconnect_required,
                applied_profile,
                applied_congestion,
                reset_sessions_count,
                ..
            }) => {
                assert!(reconnect_required);
                assert_eq!(applied_profile, ProfilePreset::Lan);
                assert_eq!(applied_congestion, CongestionAlgorithm::Cubic);
                assert_eq!(reset_sessions_count, 0);
            }
            other => panic!("expected ConfigureServerTransportAck, got {other:?}"),
        }
        conn.close(0u32.into(), b"reconnect");
    }

    // 3. Real run_client with (Lan, Cubic) now sees server already matches -> runs E2E cleanly.
    let app_script = r#"
import os, socket, struct
disp = os.environ["WAYLAND_DISPLAY"]
if not os.path.isabs(disp):
    disp = os.path.join(os.environ["XDG_RUNTIME_DIR"], disp)
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.connect(disp)
msg = struct.pack("<IHHI", 1, 1, 12, 2) + struct.pack("<IHHI", 1, 0, 12, 3)
s.sendall(msg)
s.settimeout(5.0)
buf = b""
while len(buf) < 12:
    chunk = s.recv(64)
    if not chunk:
        raise RuntimeError("EOF waiting for wl_callback.done")
    buf += chunk
obj, op, sz, data = struct.unpack("<IHHI", buf[:12])
assert (obj, op, sz, data) == (3, 0, 12, 77), f"unexpected reply: {(obj, op, sz, data)}"
s.close()
"#;

    let cli_opts_lan = ClientOpts {
        connect: server_addr,
        server_name: "quic-waypipe-server".to_string(),
        cert: certs.client_cert.clone(),
        key: certs.client_key.clone(),
        server_ca: certs.server_cert.clone(),
        waypipe_bin: PathBuf::from("waypipe"),
        socket_dir: dir.path().to_path_buf(),
        profile: Some(ProfilePreset::Lan),
        compress: None,
        no_gpu: true,
        video: None,
        threads: Some(1),
        display: Some(
            dir.path()
                .join("remote-wl-reconf-lan")
                .to_string_lossy()
                .into_owned(),
        ),
        single_stream: false,
        bulk_threshold_kb: None,
        audio: AudioMode::None,
        audio_mic: false,
        audio_bitrate_kbps: None,
        xwayland: false,
        congestion: Some(CongestionAlgorithm::Cubic),
        waypipe_debug: false,
        command: vec![
            "python3".to_string(),
            "-c".to_string(),
            app_script.to_string(),
        ],
        local_wayland_display: Some(comp_sock.to_string_lossy().into_owned()),
        local_pulse_server: None,
        local_pulse_cookie: None,
        diagnostics_ctx: None,
        force_reconfigure: false,
        confirm_dialog_bin_override: None,
    };
    let exit_code = tokio::time::timeout(Duration::from_secs(15), run_client(cli_opts_lan))
        .await
        .expect("reconfigured E2E timed out")
        .expect("reconfigured E2E failed");
    assert_eq!(exit_code, 0);

    // 4. Subsequent check confirming (Lan, Cubic) is cached on server (reconnect_required=false)
    //    while switching to (Wan, Bbr) requires reconnect again.
    {
        let conn = ep
            .connect(server_addr, "quic-waypipe-server")
            .unwrap()
            .await
            .unwrap();
        let (mut s, mut r) = conn.open_bi().await.unwrap();
        write_control_msg(
            &mut s,
            &ControlMsg::ConfigureServerTransport {
                profile: ProfilePreset::Lan,
                congestion: CongestionAlgorithm::Cubic,
                force_reset_sessions: true,
            },
        )
        .await
        .unwrap();
        match read_control_msg(&mut r).await.unwrap() {
            Some(ControlMsg::ConfigureServerTransportAck {
                reconnect_required, ..
            }) => assert!(!reconnect_required),
            other => panic!("expected no-reconnect Ack, got {other:?}"),
        }

        write_control_msg(
            &mut s,
            &ControlMsg::ConfigureServerTransport {
                profile: ProfilePreset::Wan,
                congestion: CongestionAlgorithm::Bbr,
                force_reset_sessions: true,
            },
        )
        .await
        .unwrap();
        match read_control_msg(&mut r).await.unwrap() {
            Some(ControlMsg::ConfigureServerTransportAck {
                reconnect_required,
                applied_profile,
                applied_congestion,
                ..
            }) => {
                assert!(reconnect_required);
                assert_eq!(applied_profile, ProfilePreset::Wan);
                assert_eq!(applied_congestion, CongestionAlgorithm::Bbr);
            }
            other => panic!("expected reconnect Ack for Wan/Bbr, got {other:?}"),
        }
        conn.close(0u32.into(), b"done");
    }

    let _ = tokio::time::timeout(Duration::from_secs(3), comp_task).await;
    srv_task.abort();
}

#[tokio::test]
async fn test_server_transport_reconfigure_resets_existing_sessions_only_on_mismatch() {
    let dir = TempDirGuard::new("qwp-srv-reset");
    let certs = generate_keypair_files(dir.path(), "quic-waypipe-server").unwrap();

    let mock_waypipe = dir.path().join("mock-waypipe-hold.py");
    make_executable_script(
        &mock_waypipe,
        r#"#!/usr/bin/env python3
import sys, time
if "server" in sys.argv:
    time.sleep(30)
"#,
    );

    let (ready_tx, ready_rx) = oneshot::channel::<SocketAddr>();
    let srv_opts = ServerOpts {
        listen: "127.0.0.1:0".parse().unwrap(),
        cert: certs.server_cert.clone(),
        key: certs.server_key.clone(),
        client_ca: certs.client_cert.clone(),
        waypipe_bin: mock_waypipe,
        socket_dir: dir.path().to_path_buf(),
    };
    let srv_task = tokio::spawn(async move {
        let _ = run_server_with_ready(srv_opts, Some(ready_tx)).await;
    });
    let server_addr = ready_rx.await.unwrap();

    let cli_cfg = build_client_config_with_settings(
        &certs.client_cert,
        &certs.client_key,
        &certs.server_cert,
        &NetworkProfile::from_preset(ProfilePreset::Wan).quic,
    )
    .unwrap();
    let ep = build_client_endpoint("127.0.0.1:0".parse().unwrap(), cli_cfg).unwrap();

    // Start Session A under default (Wan, Bbr).
    let conn_a = ep
        .connect(server_addr, "quic-waypipe-server")
        .unwrap()
        .await
        .unwrap();
    let (mut send_a, mut recv_a) = conn_a.open_bi().await.unwrap();
    write_control_msg(
        &mut send_a,
        &ControlMsg::ConfigureServerTransport {
            profile: ProfilePreset::Wan,
            congestion: CongestionAlgorithm::Bbr,
            force_reset_sessions: true,
        },
    )
    .await
    .unwrap();
    match read_control_msg(&mut recv_a).await.unwrap() {
        Some(ControlMsg::ConfigureServerTransportAck {
            reconnect_required, ..
        }) => assert!(!reconnect_required),
        other => panic!("expected no-reconnect Ack for Session A, got {other:?}"),
    }

    let init_a = quic_waypipe_core::control::SessionInit {
        command: vec!["hold".to_string()],
        compress: "none".to_string(),
        no_gpu: true,
        video: None,
        display: None,
        mode: quic_waypipe_core::control::BridgeMode::MultiStream,
        bulk_threshold_kb: 256,
        audio: AudioMode::None,
        audio_mic: false,
        audio_bitrate_kbps: 96,
        pulse_cookie: None,
        threads: None,
        audio_fec_loss_perc: 0,
        audio_dtx: false,
        runtime_params: None,
        xwayland: false,
        waypipe_debug: false,
        video_explicit: false,
        forward_remote_logs: false,
    };
    write_control_msg(&mut send_a, &ControlMsg::Init(Box::new(init_a)))
        .await
        .unwrap();
    match read_control_msg(&mut recv_a).await.unwrap() {
        Some(ControlMsg::Ready { .. }) => {}
        other => panic!("expected Ready for Session A, got {other:?}"),
    }

    // Client B uses matching (Wan, Bbr) -> no reset, Session A stays responsive.
    {
        let conn_b = ep
            .connect(server_addr, "quic-waypipe-server")
            .unwrap()
            .await
            .unwrap();
        let (mut send_b, mut recv_b) = conn_b.open_bi().await.unwrap();
        write_control_msg(
            &mut send_b,
            &ControlMsg::ConfigureServerTransport {
                profile: ProfilePreset::Wan,
                congestion: CongestionAlgorithm::Bbr,
                force_reset_sessions: true,
            },
        )
        .await
        .unwrap();
        match read_control_msg(&mut recv_b).await.unwrap() {
            Some(ControlMsg::ConfigureServerTransportAck {
                reconnect_required,
                reset_sessions_count,
                ..
            }) => {
                assert!(!reconnect_required);
                assert_eq!(reset_sessions_count, 0);
            }
            other => panic!("expected matching Ack for Client B, got {other:?}"),
        }
        conn_b.close(0u32.into(), b"done");
    }

    write_control_msg(&mut send_a, &ControlMsg::Ping(99))
        .await
        .unwrap();
    match read_control_msg(&mut recv_a).await.unwrap() {
        Some(ControlMsg::Pong(99)) => {}
        other => panic!("Session A should still be alive after matching Client B, got {other:?}"),
    }

    // Client C requests (Slow, Bbr) -> distinct from Wan, must reconfigure & reset Session A.
    {
        let conn_c = ep
            .connect(server_addr, "quic-waypipe-server")
            .unwrap()
            .await
            .unwrap();
        let (mut send_c, mut recv_c) = conn_c.open_bi().await.unwrap();
        write_control_msg(
            &mut send_c,
            &ControlMsg::ConfigureServerTransport {
                profile: ProfilePreset::Slow,
                congestion: CongestionAlgorithm::Bbr,
                force_reset_sessions: true,
            },
        )
        .await
        .unwrap();
        match read_control_msg(&mut recv_c).await.unwrap() {
            Some(ControlMsg::ConfigureServerTransportAck {
                reconnect_required,
                applied_profile,
                applied_congestion,
                reset_sessions_count,
                ..
            }) => {
                assert!(reconnect_required);
                assert_eq!(applied_profile, ProfilePreset::Slow);
                assert_eq!(applied_congestion, CongestionAlgorithm::Bbr);
                assert_eq!(reset_sessions_count, 1);
            }
            other => panic!("expected reconnect+reset Ack for Client C, got {other:?}"),
        }
        conn_c.close(0u32.into(), b"reconnect");
    }

    tokio::time::timeout(Duration::from_secs(2), conn_a.closed())
        .await
        .expect("Session A connection was not closed after mismatched transport reconfigure");

    // Reconnected Client C can start a fresh session cleanly on (Slow, Bbr).
    {
        let conn_c2 = ep
            .connect(server_addr, "quic-waypipe-server")
            .unwrap()
            .await
            .unwrap();
        let (mut send_c2, mut recv_c2) = conn_c2.open_bi().await.unwrap();
        let init_c = quic_waypipe_core::control::SessionInit {
            command: vec!["hold".to_string()],
            compress: "zstd=1".to_string(),
            no_gpu: true,
            video: None,
            display: None,
            mode: quic_waypipe_core::control::BridgeMode::MultiStream,
            bulk_threshold_kb: 256,
            audio: AudioMode::None,
            audio_mic: false,
            audio_bitrate_kbps: 96,
            pulse_cookie: None,
            threads: None,
            audio_fec_loss_perc: 0,
            audio_dtx: false,
            runtime_params: None,
            xwayland: false,
            waypipe_debug: false,
            video_explicit: false,
            forward_remote_logs: false,
        };
        write_control_msg(&mut send_c2, &ControlMsg::Init(Box::new(init_c)))
            .await
            .unwrap();
        match read_control_msg(&mut recv_c2).await.unwrap() {
            Some(ControlMsg::Ready { .. }) => {}
            other => panic!("expected Ready for reconnected Client C, got {other:?}"),
        }
        conn_c2.close(0u32.into(), b"done");
    }

    srv_task.abort();
}

#[tokio::test]
async fn test_e2e_video_inactive_detection_persists_diagnostics_and_respects_dismiss() {
    let dir = TempDirGuard::new("qwp-e2e-vid-diag");
    let certs = generate_keypair_files(dir.path(), "quic-waypipe-server").unwrap();
    let cfg_dir = dir.path().join("cfg");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    let comp_sock = dir.path().join("dummy-wayland-diag");
    let _comp_listener = UnixListener::bind(&comp_sock).unwrap();

    let notify_log = dir.path().join("notify.log");
    let mock_notify = dir.path().join("mock-notify.sh");
    make_executable_script(
        &mock_notify,
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {:?}\n",
            notify_log.to_string_lossy().as_ref()
        ),
    );

    let mock_waypipe = dir.path().join("mock-waypipe-diag.py");
    make_executable_script(
        &mock_waypipe,
        r#"#!/usr/bin/env python3
import os, socket, struct, sys, time

args = sys.argv[1:]
sock_path = args[args.index("-s") + 1]
init_hdr = bytes([0x8c, 0x0a, 0x01, 0x00]) + b"\x00" * 12

if "client" in args:
    if os.path.exists(sock_path):
        os.unlink(sock_path)
    srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    srv.bind(sock_path)
    srv.listen(1)
    conn, _ = srv.accept()
    total = 0
    while True:
        chunk = conn.recv(65536)
        if not chunk:
            break
        total += len(chunk)
    conn.close()
    srv.close()
    sys.exit(0)
elif "server" in args:
    time.sleep(0.15)
    cli = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    cli.connect(sock_path)
    cli.sendall(init_hdr)
    # 9 x 1 MiB BufferDiff (tag 6) packets -> >= 8 MiB threshold with 0 video packets.
    pkt_len = 1024 * 1024
    hdr = struct.pack("<I", (pkt_len << 5) | 6)
    pkt = hdr + (b"\x5a" * (pkt_len - 4))
    for _ in range(9):
        cli.sendall(pkt)
    # Allow server bridge and control stream to flush VideoInactiveDetected before closing.
    time.sleep(0.35)
    cli.close()
    sys.exit(0)
"#,
    );

    let (ready_tx, ready_rx) = oneshot::channel::<SocketAddr>();
    let srv_opts = ServerOpts {
        listen: "127.0.0.1:0".parse().unwrap(),
        cert: certs.server_cert.clone(),
        key: certs.server_key.clone(),
        client_ca: certs.client_cert.clone(),
        waypipe_bin: mock_waypipe.clone(),
        socket_dir: dir.path().to_path_buf(),
    };
    let srv_task = tokio::spawn(async move {
        let _ = run_server_with_ready(srv_opts, Some(ready_tx)).await;
    });
    let server_addr = ready_rx.await.unwrap();

    let run_once = |mock_notify_path: PathBuf| {
        let cli_opts = ClientOpts {
            connect: server_addr,
            server_name: "quic-waypipe-server".to_string(),
            cert: certs.client_cert.clone(),
            key: certs.client_key.clone(),
            server_ca: certs.server_cert.clone(),
            waypipe_bin: mock_waypipe.clone(),
            socket_dir: dir.path().to_path_buf(),
            profile: Some(ProfilePreset::Wan),
            compress: Some("lz4".to_string()),
            no_gpu: false,
            video: Some("h264,hw,bpf=250000".to_string()),
            threads: None,
            display: None,
            single_stream: false,
            bulk_threshold_kb: None,
            audio: AudioMode::None,
            audio_mic: false,
            audio_bitrate_kbps: None,
            xwayland: false,
            congestion: None,
            waypipe_debug: false,
            command: vec!["firefox".to_string()],
            local_wayland_display: Some(comp_sock.to_string_lossy().into_owned()),
            local_pulse_server: None,
            local_pulse_cookie: None,
            diagnostics_ctx: Some(ClientDiagnosticsContext {
                config_dir: cfg_dir.clone(),
                device_id: "dev-test".to_string(),
                device_name: "Test Host".to_string(),
                app_id: Some("firefox.desktop".to_string()),
                app_name: "Firefox".to_string(),
                notify_bin_override: Some(mock_notify_path),
                disable_desktop_notify: false,
            }),
            force_reconfigure: false,
            confirm_dialog_bin_override: None,
        };
        run_client(cli_opts)
    };

    // Session 1: diagnostics recorded + desktop notification fired once.
    let code1 = tokio::time::timeout(Duration::from_secs(15), run_once(mock_notify.clone()))
        .await
        .expect("session 1 timed out")
        .expect("session 1 failed");
    assert_eq!(code1, 0);

    let diag1 = AppDiagnosticsFile::load_or_default(&cfg_dir);
    let entry1 = diag1
        .get("dev-test", "firefox.desktop")
        .expect("expected persisted diagnostic for firefox.desktop");
    assert!(matches!(
        entry1.issue,
        VideoDiagnosticKind::VideoInactive { buffer_bytes }
            if buffer_bytes >= VIDEO_INACTIVE_WARN_BUFFER_BYTES
    ));
    assert!(!entry1.dismissed);
    assert_eq!(entry1.video_spec.as_deref(), Some("h264,hw,bpf=250000"));

    let notify_txt = std::fs::read_to_string(&notify_log).expect("mock notify should have run");
    let lines: Vec<&str> = notify_txt.lines().collect();
    assert_eq!(lines.len(), 1);
    assert!(lines[0].contains("-a quic-waypipe"));
    assert!(lines[0].contains("Firefox"));

    // Dismiss warning, remove log, run Session 2 -> persisted dismissed=true & no desktop notify.
    dismiss_app_diagnostic(&cfg_dir, "dev-test", "firefox.desktop").unwrap();
    std::fs::remove_file(&notify_log).unwrap();

    let code2 = tokio::time::timeout(Duration::from_secs(15), run_once(mock_notify))
        .await
        .expect("session 2 timed out")
        .expect("session 2 failed");
    assert_eq!(code2, 0);

    let diag2 = AppDiagnosticsFile::load_or_default(&cfg_dir);
    let entry2 = diag2.get("dev-test", "firefox.desktop").unwrap();
    assert!(entry2.dismissed);
    assert!(
        !notify_log.exists(),
        "dismissed diagnostic must suppress desktop notification"
    );

    srv_task.abort();
}

#[tokio::test]
async fn test_e2e_server_waypipe_av1_size_error_notifies_client_and_persists_diagnostics() {
    let dir = TempDirGuard::new("qwp-e2e-av1-size-err");
    let certs = generate_keypair_files(dir.path(), "quic-waypipe-server").unwrap();
    let cfg_dir = dir.path().join("cfg");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    let comp_sock = dir.path().join("dummy-wayland-av1");
    let _comp_listener = UnixListener::bind(&comp_sock).unwrap();

    let notify_log = dir.path().join("notify.log");
    let mock_notify = dir.path().join("mock-notify.sh");
    make_executable_script(
        &mock_notify,
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {:?}\n",
            notify_log.to_string_lossy().as_ref()
        ),
    );

    let mock_waypipe = dir.path().join("mock-waypipe-av1.py");
    make_executable_script(
        &mock_waypipe,
        r#"#!/usr/bin/env python3
import os, socket, sys, time

args = sys.argv[1:]
sock_path = args[args.index("-s") + 1]
if "client" in args:
    if os.path.exists(sock_path):
        os.unlink(sock_path)
    srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    srv.bind(sock_path)
    srv.listen(1)
    time.sleep(30)
elif "server" in args:
    sys.stderr.write("waypipe-server internal error: src/video.rs:1449: Stream image size 64x64 is too small (< 128x128)\n")
    sys.stderr.flush()
    sys.exit(1)
"#,
    );

    let (ready_tx, ready_rx) = oneshot::channel::<SocketAddr>();
    let srv_opts = ServerOpts {
        listen: "127.0.0.1:0".parse().unwrap(),
        cert: certs.server_cert.clone(),
        key: certs.server_key.clone(),
        client_ca: certs.client_cert.clone(),
        waypipe_bin: mock_waypipe.clone(),
        socket_dir: dir.path().to_path_buf(),
    };
    let srv_task = tokio::spawn(async move {
        let _ = run_server_with_ready(srv_opts, Some(ready_tx)).await;
    });
    let server_addr = ready_rx.await.unwrap();

    let run_once = |mock_notify_path: PathBuf| {
        let cli_opts = ClientOpts {
            connect: server_addr,
            server_name: "quic-waypipe-server".to_string(),
            cert: certs.client_cert.clone(),
            key: certs.client_key.clone(),
            server_ca: certs.server_cert.clone(),
            waypipe_bin: mock_waypipe.clone(),
            socket_dir: dir.path().to_path_buf(),
            profile: Some(ProfilePreset::Wan),
            compress: Some("lz4".to_string()),
            no_gpu: true,
            video: Some("av1,sw".to_string()),
            threads: None,
            display: None,
            single_stream: false,
            bulk_threshold_kb: None,
            audio: AudioMode::None,
            audio_mic: false,
            audio_bitrate_kbps: None,
            xwayland: false,
            congestion: None,
            waypipe_debug: false,
            command: vec!["firefox".to_string()],
            local_wayland_display: Some(comp_sock.to_string_lossy().into_owned()),
            local_pulse_server: None,
            local_pulse_cookie: None,
            diagnostics_ctx: Some(ClientDiagnosticsContext {
                config_dir: cfg_dir.clone(),
                device_id: "dev-test".to_string(),
                device_name: "Test Host".to_string(),
                app_id: Some("firefox.desktop".to_string()),
                app_name: "Firefox".to_string(),
                notify_bin_override: Some(mock_notify_path),
                disable_desktop_notify: false,
            }),
            force_reconfigure: false,
            confirm_dialog_bin_override: None,
        };
        run_client(cli_opts)
    };

    let code1 = tokio::time::timeout(Duration::from_secs(15), run_once(mock_notify.clone()))
        .await
        .expect("session 1 timed out")
        .expect("session 1 failed");
    assert_eq!(code1, 1);

    let diag1 = AppDiagnosticsFile::load_or_default(&cfg_dir);
    let entry1 = diag1
        .get("dev-test", "firefox.desktop")
        .expect("expected persisted video error diagnostic");
    assert!(matches!(
        entry1.issue,
        VideoDiagnosticKind::VideoError {
            side: VideoErrorSide::Server,
            kind: VideoErrorKind::ImageSizeTooSmall,
            ref detail,
        } if detail.contains("128x128")
    ));
    assert_eq!(entry1.video_spec.as_deref(), Some("av1,sw"));
    assert!(!entry1.dismissed);

    let notify_txt = std::fs::read_to_string(&notify_log).expect("mock notify should have run");
    assert!(notify_txt.contains("Firefox"));
    assert!(notify_txt.contains("128x128"));

    // Dismissing suppresses repeat notification for the same (Server, ImageSizeTooSmall) error.
    dismiss_app_diagnostic(&cfg_dir, "dev-test", "firefox.desktop").unwrap();
    std::fs::remove_file(&notify_log).unwrap();

    let code2 = tokio::time::timeout(Duration::from_secs(15), run_once(mock_notify))
        .await
        .expect("session 2 timed out")
        .expect("session 2 failed");
    assert_eq!(code2, 1);
    assert!(
        !notify_log.exists(),
        "dismissed video error must suppress desktop notification"
    );

    srv_task.abort();
}

#[tokio::test]
async fn test_e2e_client_waypipe_format_unsupported_notifies_and_persists_diagnostics() {
    let dir = TempDirGuard::new("qwp-e2e-cli-fmt-err");
    let certs = generate_keypair_files(dir.path(), "quic-waypipe-server").unwrap();
    let cfg_dir = dir.path().join("cfg");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    let comp_sock = dir.path().join("dummy-wayland-fmt");
    let _comp_listener = UnixListener::bind(&comp_sock).unwrap();

    let notify_log = dir.path().join("notify.log");
    let mock_notify = dir.path().join("mock-notify.sh");
    make_executable_script(
        &mock_notify,
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {:?}\n",
            notify_log.to_string_lossy().as_ref()
        ),
    );

    let mock_waypipe = dir.path().join("mock-waypipe-fmt.py");
    make_executable_script(
        &mock_waypipe,
        r#"#!/usr/bin/env python3
import os, socket, sys, time

args = sys.argv[1:]
sock_path = args[args.index("-s") + 1]
if "client" in args:
    if os.path.exists(sock_path):
        os.unlink(sock_path)
    srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    srv.bind(sock_path)
    srv.listen(1)
    # Give session a brief moment to complete Ready handshake, then emit format error and exit.
    time.sleep(0.35)
    sys.stderr.write("waypipe-client internal error: src/mainloop.rs:1740: Video format H264 at 1280x720 is not supported\n")
    sys.stderr.flush()
    srv.close()
    sys.exit(1)
elif "server" in args:
    time.sleep(10)
"#,
    );

    let (ready_tx, ready_rx) = oneshot::channel::<SocketAddr>();
    let srv_opts = ServerOpts {
        listen: "127.0.0.1:0".parse().unwrap(),
        cert: certs.server_cert.clone(),
        key: certs.server_key.clone(),
        client_ca: certs.client_cert.clone(),
        waypipe_bin: mock_waypipe.clone(),
        socket_dir: dir.path().to_path_buf(),
    };
    let srv_task = tokio::spawn(async move {
        let _ = run_server_with_ready(srv_opts, Some(ready_tx)).await;
    });
    let server_addr = ready_rx.await.unwrap();

    let cli_opts = ClientOpts {
        connect: server_addr,
        server_name: "quic-waypipe-server".to_string(),
        cert: certs.client_cert,
        key: certs.client_key,
        server_ca: certs.server_cert,
        waypipe_bin: mock_waypipe,
        socket_dir: dir.path().to_path_buf(),
        profile: Some(ProfilePreset::Wan),
        compress: Some("lz4".to_string()),
        no_gpu: true,
        video: Some("h264,hw".to_string()),
        threads: None,
        display: None,
        single_stream: false,
        bulk_threshold_kb: None,
        audio: AudioMode::None,
        audio_mic: false,
        audio_bitrate_kbps: None,
        xwayland: false,
        congestion: None,
        waypipe_debug: false,
        command: vec!["firefox".to_string()],
        local_wayland_display: Some(comp_sock.to_string_lossy().into_owned()),
        local_pulse_server: None,
        local_pulse_cookie: None,
        diagnostics_ctx: Some(ClientDiagnosticsContext {
            config_dir: cfg_dir.clone(),
            device_id: "dev-test".to_string(),
            device_name: "Test Host".to_string(),
            app_id: Some("firefox.desktop".to_string()),
            app_name: "Firefox".to_string(),
            notify_bin_override: Some(mock_notify),
            disable_desktop_notify: false,
        }),
        force_reconfigure: false,
        confirm_dialog_bin_override: None,
    };

    let code = tokio::time::timeout(Duration::from_secs(15), run_client(cli_opts))
        .await
        .expect("client format error session timed out")
        .expect("client format error session failed");
    assert_eq!(code, 1);

    let diag = AppDiagnosticsFile::load_or_default(&cfg_dir);
    let entry = diag
        .get("dev-test", "firefox.desktop")
        .expect("expected persisted client video format diagnostic");
    assert!(matches!(
        entry.issue,
        VideoDiagnosticKind::VideoError {
            side: VideoErrorSide::Client,
            kind: VideoErrorKind::FormatNotSupported,
            ref detail,
        } if detail.contains("Video format H264")
    ));
    assert_eq!(entry.video_spec.as_deref(), Some("h264,hw"));

    let notify_txt = std::fs::read_to_string(&notify_log).expect("mock notify should have run");
    assert!(notify_txt.contains("Firefox"));
    assert!(notify_txt.contains("H264"));

    srv_task.abort();
}

#[tokio::test]
async fn test_transport_reconfigure_confirmation_dialog_yes_and_no() {
    let dir = TempDirGuard::new("qwp-h8-confirm");
    let certs = generate_keypair_files(dir.path(), "quic-waypipe-server").unwrap();

    let mock_waypipe = dir.path().join("mock-waypipe-h8.py");
    let app_a_ran_marker = dir.path().join("app-a-ran.txt");
    make_executable_script(
        &mock_waypipe,
        &format!(
            r#"#!/usr/bin/env python3
import os, socket, sys, time
if "client" in sys.argv:
    idx = sys.argv.index("-s")
    sock_path = sys.argv[idx + 1]
    srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    srv.bind(sock_path)
    srv.listen(1)
    time.sleep(10)
elif "server" in sys.argv:
    cmd = sys.argv[sys.argv.index("--") + 1:]
    if cmd and cmd[0] == "appA":
        with open({marker:?}, "w") as f:
            f.write("launched")
    else:
        time.sleep(30)
"#,
            marker = app_a_ran_marker.to_string_lossy().into_owned()
        ),
    );

    let confirm_no = dir.path().join("confirm-no.sh");
    let dialog_log = dir.path().join("dialog.log");
    make_executable_script(
        &confirm_no,
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {}\nexit 1\n",
            dialog_log.display()
        ),
    );
    let confirm_yes = dir.path().join("confirm-yes.sh");
    make_executable_script(
        &confirm_yes,
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {}\nexit 0\n",
            dialog_log.display()
        ),
    );

    let (ready_tx, ready_rx) = oneshot::channel::<SocketAddr>();
    let srv_opts = ServerOpts {
        listen: "127.0.0.1:0".parse().unwrap(),
        cert: certs.server_cert.clone(),
        key: certs.server_key.clone(),
        client_ca: certs.client_cert.clone(),
        waypipe_bin: mock_waypipe.clone(),
        socket_dir: dir.path().to_path_buf(),
    };
    let srv_task = tokio::spawn(async move {
        let _ = run_server_with_ready(srv_opts, Some(ready_tx)).await;
    });
    let server_addr = ready_rx.await.unwrap();

    // Establish Session B ("appB") on default (Wan, Bbr).
    let cli_cfg = build_client_config_with_settings(
        &certs.client_cert,
        &certs.client_key,
        &certs.server_cert,
        &NetworkProfile::from_preset(ProfilePreset::Wan).quic,
    )
    .unwrap();
    let ep = build_client_endpoint("127.0.0.1:0".parse().unwrap(), cli_cfg).unwrap();
    let conn_b = ep
        .connect(server_addr, "quic-waypipe-server")
        .unwrap()
        .await
        .unwrap();
    let (mut send_b, mut recv_b) = conn_b.open_bi().await.unwrap();
    let init_b = quic_waypipe_core::control::SessionInit {
        command: vec!["/usr/bin/appB".to_string()],
        compress: "none".to_string(),
        no_gpu: true,
        video: None,
        display: None,
        mode: quic_waypipe_core::control::BridgeMode::MultiStream,
        bulk_threshold_kb: 256,
        audio: AudioMode::None,
        audio_mic: false,
        audio_bitrate_kbps: 96,
        pulse_cookie: None,
        threads: None,
        audio_fec_loss_perc: 0,
        audio_dtx: false,
        runtime_params: None,
        xwayland: false,
        waypipe_debug: false,
        video_explicit: false,
        forward_remote_logs: false,
    };
    write_control_msg(&mut send_b, &ControlMsg::Init(Box::new(init_b)))
        .await
        .unwrap();
    assert!(matches!(
        read_control_msg(&mut recv_b).await.unwrap(),
        Some(ControlMsg::Ready { .. })
    ));

    // Verify GUI's fetch_active_sessions RPC observes Session B.
    let (count, labels) = quic_waypipe_core::rpc::fetch_active_sessions(
        server_addr,
        "quic-waypipe-server",
        &certs.client_cert,
        &certs.client_key,
        &certs.server_cert,
    )
    .await
    .unwrap();
    assert_eq!(count, 1);
    assert_eq!(labels, vec!["appB".to_string()]);

    // Case 1: App A launches with Slow profile and user answers NO -> App A does NOT launch, Session B stays alive.
    let opts_no = ClientOpts {
        connect: server_addr,
        server_name: "quic-waypipe-server".to_string(),
        cert: certs.client_cert.clone(),
        key: certs.client_key.clone(),
        server_ca: certs.server_cert.clone(),
        waypipe_bin: mock_waypipe.clone(),
        socket_dir: dir.path().to_path_buf(),
        profile: Some(ProfilePreset::Slow),
        compress: Some("none".to_string()),
        no_gpu: true,
        video: None,
        threads: None,
        display: None,
        single_stream: false,
        bulk_threshold_kb: None,
        audio: AudioMode::None,
        audio_mic: false,
        audio_bitrate_kbps: None,
        xwayland: false,
        congestion: None,
        waypipe_debug: false,
        command: vec!["appA".to_string()],
        local_wayland_display: None,
        local_pulse_server: None,
        local_pulse_cookie: None,
        diagnostics_ctx: None,
        force_reconfigure: false,
        confirm_dialog_bin_override: Some(confirm_no),
    };
    let code_no = tokio::time::timeout(Duration::from_secs(10), run_client(opts_no))
        .await
        .expect("cancelled client timed out")
        .expect("cancelled client should exit cleanly");
    assert_eq!(code_no, 0);
    assert!(!app_a_ran_marker.exists(), "appA must not run when user declines");

    let dialog_txt = std::fs::read_to_string(&dialog_log).expect("dialog should have been invoked");
    assert!(dialog_txt.contains("appB"));
    assert!(dialog_txt.contains("appA"));

    write_control_msg(&mut send_b, &ControlMsg::Ping(77))
        .await
        .unwrap();
    assert!(matches!(
        read_control_msg(&mut recv_b).await.unwrap(),
        Some(ControlMsg::Pong(77))
    ));

    // Case 2: App A launches with Slow profile and user answers YES -> Session B closes, App A launches under Slow.
    let opts_yes = ClientOpts {
        connect: server_addr,
        server_name: "quic-waypipe-server".to_string(),
        cert: certs.client_cert.clone(),
        key: certs.client_key.clone(),
        server_ca: certs.server_cert.clone(),
        waypipe_bin: mock_waypipe,
        socket_dir: dir.path().to_path_buf(),
        profile: Some(ProfilePreset::Slow),
        compress: Some("none".to_string()),
        no_gpu: true,
        video: None,
        threads: None,
        display: None,
        single_stream: false,
        bulk_threshold_kb: None,
        audio: AudioMode::None,
        audio_mic: false,
        audio_bitrate_kbps: None,
        xwayland: false,
        congestion: None,
        waypipe_debug: false,
        command: vec!["appA".to_string()],
        local_wayland_display: None,
        local_pulse_server: None,
        local_pulse_cookie: None,
        diagnostics_ctx: None,
        force_reconfigure: false,
        confirm_dialog_bin_override: Some(confirm_yes),
    };
    let code_yes = tokio::time::timeout(Duration::from_secs(15), run_client(opts_yes))
        .await
        .expect("confirmed client timed out")
        .expect("confirmed client failed");
    assert_eq!(code_yes, 0);
    assert!(app_a_ran_marker.exists(), "appA must launch after user confirms");

    tokio::time::timeout(Duration::from_secs(2), conn_b.closed())
        .await
        .expect("Session B should be closed after user confirmed transport reconfigure");

    srv_task.abort();
}

#[tokio::test]
async fn test_server_error_propagation_missing_waypipe_and_unclassified_stderr_fallback() {
    use std::os::unix::fs::PermissionsExt;

    let dir = TempDirGuard::new("qwp-srv-err-prop");
    let srv_cfg_dir = dir.path().join("srv-cfg");
    let srv_certs_dir = srv_cfg_dir.join("server");
    std::fs::create_dir_all(&srv_certs_dir).unwrap();
    let certs = generate_keypair_files(&srv_certs_dir, "quic-waypipe-server").unwrap();

    // Case 1: missing remote waypipe binary -> client receives clear error AND server/client error-logs.json record it.
    let (ready_tx_1, ready_rx_1) = oneshot::channel();
    let srv_1 = tokio::spawn(run_server_with_ready(
        ServerOpts {
            listen: "127.0.0.1:0".parse().unwrap(),
            cert: certs.server_cert.clone(),
            key: certs.server_key.clone(),
            client_ca: certs.client_cert.clone(),
            waypipe_bin: dir.path().join("missing-waypipe-bin"),
            socket_dir: dir.path().to_path_buf(),
        },
        Some(ready_tx_1),
    ));
    let addr_1 = ready_rx_1.await.unwrap();

    let mock_client_wp = dir.path().join("mock-client-waypipe.sh");
    std::fs::write(
        &mock_client_wp,
        "#!/bin/sh\nSOCK=\"\"\nwhile [ $# -gt 0 ]; do\n  if [ \"$1\" = \"-s\" ]; then SOCK=\"$2\"; shift 2; continue; fi\n  shift\ndone\npython3 -c \"import socket,sys,time; s=socket.socket(socket.AF_UNIX,socket.SOCK_STREAM); s.bind(sys.argv[1]); s.listen(1); time.sleep(10)\" \"$SOCK\" &\nPID=$!\ntrap 'kill $PID 2>/dev/null; exit 0' TERM INT\nwait $PID\n",
    )
    .unwrap();
    std::fs::set_permissions(&mock_client_wp, std::fs::Permissions::from_mode(0o755)).unwrap();

    let cli_cfg_1 = dir.path().join("cli-cfg-1");
    let err_1 = run_client(ClientOpts {
        connect: addr_1,
        server_name: "quic-waypipe-server".to_string(),
        cert: certs.client_cert.clone(),
        key: certs.client_key.clone(),
        server_ca: certs.server_cert.clone(),
        waypipe_bin: mock_client_wp.clone(),
        socket_dir: dir.path().to_path_buf(),
        profile: Some(ProfilePreset::Wan),
        compress: Some("none".to_string()),
        no_gpu: true,
        video: None,
        threads: None,
        display: None,
        single_stream: false,
        bulk_threshold_kb: None,
        audio: AudioMode::None,
        audio_mic: false,
        audio_bitrate_kbps: None,
        xwayland: false,
        congestion: None,
        waypipe_debug: false,
        command: vec!["true".to_string()],
        local_wayland_display: None,
        local_pulse_server: None,
        local_pulse_cookie: None,
        diagnostics_ctx: Some(ClientDiagnosticsContext {
            config_dir: cli_cfg_1.clone(),
            device_id: "dev-1".to_string(),
            device_name: "Dev 1".to_string(),
            app_id: Some("app.desktop".to_string()),
            app_name: "App".to_string(),
            notify_bin_override: None,
            disable_desktop_notify: true,
        }),
        force_reconfigure: true,
        confirm_dialog_bin_override: None,
    })
    .await
    .unwrap_err();
    assert!(
        format!("{err_1:#}").contains("not found on remote host"),
        "unexpected error: {err_1:#}"
    );
    srv_1.abort();

    let srv_logs_1 = ErrorLogFile::load_or_default(&srv_cfg_dir);
    assert!(
        srv_logs_1
            .entries
            .iter()
            .any(|e| e.level == ErrorLogLevel::Warn && e.message.contains("missing-waypipe-bin")),
        "server error-logs.json should record startup missing waypipe WARN"
    );
    assert!(
        srv_logs_1
            .entries
            .iter()
            .any(|e| e.level == ErrorLogLevel::Error && e.message.contains("not found on remote host")),
        "server error-logs.json should record session spawn error"
    );
    let cli_logs_1 = ErrorLogFile::load_or_default(&cli_cfg_1);
    assert!(
        cli_logs_1
            .entries
            .iter()
            .any(|e| e.level == ErrorLogLevel::Error && e.message.contains("not found on remote host")),
        "client error-logs.json should record server error"
    );

    // Case 2: waypipe server prints an unclassified stderr line and exits 5 -> fallback RemoteLog reaches client!
    let mock_srv_wp = dir.path().join("mock-server-waypipe-fail.sh");
    std::fs::write(
        &mock_srv_wp,
        "#!/bin/sh\nsleep 0.1\necho 'fatal custom compositor failure xyz' >&2\nexit 5\n",
    )
    .unwrap();
    std::fs::set_permissions(&mock_srv_wp, std::fs::Permissions::from_mode(0o755)).unwrap();

    let (ready_tx_2, ready_rx_2) = oneshot::channel();
    let srv_2 = tokio::spawn(run_server_with_ready(
        ServerOpts {
            listen: "127.0.0.1:0".parse().unwrap(),
            cert: certs.server_cert.clone(),
            key: certs.server_key.clone(),
            client_ca: certs.client_cert.clone(),
            waypipe_bin: mock_srv_wp,
            socket_dir: dir.path().to_path_buf(),
        },
        Some(ready_tx_2),
    ));
    let addr_2 = ready_rx_2.await.unwrap();

    let cli_cfg_2 = dir.path().join("cli-cfg-2");
    let code_2 = run_client(ClientOpts {
        connect: addr_2,
        server_name: "quic-waypipe-server".to_string(),
        cert: certs.client_cert.clone(),
        key: certs.client_key.clone(),
        server_ca: certs.server_cert.clone(),
        waypipe_bin: mock_client_wp,
        socket_dir: dir.path().to_path_buf(),
        profile: Some(ProfilePreset::Wan),
        compress: Some("none".to_string()),
        no_gpu: true,
        video: None,
        threads: None,
        display: None,
        single_stream: false,
        bulk_threshold_kb: None,
        audio: AudioMode::None,
        audio_mic: false,
        audio_bitrate_kbps: None,
        xwayland: false,
        congestion: None,
        waypipe_debug: false,
        command: vec!["true".to_string()],
        local_wayland_display: None,
        local_pulse_server: None,
        local_pulse_cookie: None,
        diagnostics_ctx: Some(ClientDiagnosticsContext {
            config_dir: cli_cfg_2.clone(),
            device_id: "dev-2".to_string(),
            device_name: "Dev 2".to_string(),
            app_id: Some("app.desktop".to_string()),
            app_name: "App".to_string(),
            notify_bin_override: None,
            disable_desktop_notify: true,
        }),
        force_reconfigure: true,
        confirm_dialog_bin_override: None,
    })
    .await
    .unwrap();
    assert_eq!(code_2, 5);
    srv_2.abort();

    let cli_logs_2 = ErrorLogFile::load_or_default(&cli_cfg_2);
    assert!(
        cli_logs_2.entries.iter().any(|e| {
            e.level == ErrorLogLevel::Error
                && e.source == "waypipe-server"
                && e.message.contains("fatal custom compositor failure xyz")
        }),
        "client error-logs.json must receive fallback server stderr, got: {:?}",
        cli_logs_2.entries
    );
}

#[tokio::test]
async fn test_client_pulse_missing_socket_warns_notifies_and_continues() {
    use std::os::unix::fs::PermissionsExt;

    let dir = TempDirGuard::new("qwp-pulse-missing-warn");
    let srv_cfg_dir = dir.path().join("srv-cfg");
    let srv_certs_dir = srv_cfg_dir.join("server");
    std::fs::create_dir_all(&srv_certs_dir).unwrap();
    let certs = generate_keypair_files(&srv_certs_dir, "quic-waypipe-server").unwrap();

    let mock_wp = dir.path().join("mock-wp.sh");
    std::fs::write(
        &mock_wp,
        "#!/bin/sh\nSOCK=\"\"\nMODE=\"\"\nwhile [ $# -gt 0 ]; do\n  if [ \"$1\" = \"-s\" ]; then SOCK=\"$2\"; shift 2; continue; fi\n  if [ \"$1\" = \"client\" ] || [ \"$1\" = \"server\" ]; then MODE=\"$1\"; fi\n  shift\ndone\nif [ \"$MODE\" = \"client\" ]; then\n  python3 -c \"import socket,sys,time; s=socket.socket(socket.AF_UNIX,socket.SOCK_STREAM); s.bind(sys.argv[1]); s.listen(1); time.sleep(10)\" \"$SOCK\" &\n  PID=$!\n  trap 'kill $PID 2>/dev/null; exit 0' TERM INT\n  wait $PID\nelse\n  sleep 0.1\n  exit 0\nfi\n",
    )
    .unwrap();
    std::fs::set_permissions(&mock_wp, std::fs::Permissions::from_mode(0o755)).unwrap();

    let notify_log = dir.path().join("warn-notify.log");
    let mock_notify = dir.path().join("mock-notify.sh");
    std::fs::write(
        &mock_notify,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n",
            notify_log.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&mock_notify, std::fs::Permissions::from_mode(0o755)).unwrap();

    let (ready_tx, ready_rx) = oneshot::channel();
    let srv = tokio::spawn(run_server_with_ready(
        ServerOpts {
            listen: "127.0.0.1:0".parse().unwrap(),
            cert: certs.server_cert.clone(),
            key: certs.server_key.clone(),
            client_ca: certs.client_cert.clone(),
            waypipe_bin: mock_wp.clone(),
            socket_dir: dir.path().to_path_buf(),
        },
        Some(ready_tx),
    ));
    let addr = ready_rx.await.unwrap();

    let cli_cfg = dir.path().join("cli-cfg");
    let code = run_client(ClientOpts {
        connect: addr,
        server_name: "quic-waypipe-server".to_string(),
        cert: certs.client_cert.clone(),
        key: certs.client_key.clone(),
        server_ca: certs.server_cert.clone(),
        waypipe_bin: mock_wp,
        socket_dir: dir.path().to_path_buf(),
        profile: Some(ProfilePreset::Wan),
        compress: Some("none".to_string()),
        no_gpu: true,
        video: None,
        threads: None,
        display: None,
        single_stream: false,
        bulk_threshold_kb: None,
        audio: AudioMode::Pulse,
        audio_mic: false,
        audio_bitrate_kbps: None,
        xwayland: false,
        congestion: None,
        waypipe_debug: false,
        command: vec!["true".to_string()],
        local_wayland_display: None,
        local_pulse_server: Some(dir.path().join("nonexistent-pulse.sock")),
        local_pulse_cookie: None,
        diagnostics_ctx: Some(ClientDiagnosticsContext {
            config_dir: cli_cfg.clone(),
            device_id: "dev-p".to_string(),
            device_name: "Dev P".to_string(),
            app_id: Some("app.desktop".to_string()),
            app_name: "PulseApp".to_string(),
            notify_bin_override: Some(mock_notify),
            disable_desktop_notify: false,
        }),
        force_reconfigure: true,
        confirm_dialog_bin_override: None,
    })
    .await
    .unwrap();
    assert_eq!(code, 0, "missing pulse socket must be continuable WARN");
    srv.abort();

    let cli_logs = ErrorLogFile::load_or_default(&cli_cfg);
    assert!(
        cli_logs.entries.iter().any(|e| {
            e.level == ErrorLogLevel::Warn
                && e.source == "audio"
                && e.message.contains("nonexistent-pulse.sock")
        }),
        "missing pulse socket WARN must be logged to error-logs.json"
    );

    // Wait briefly for detached warn notification thread to write mock log
    for _ in 0..40 {
        if notify_log.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let notify_txt = std::fs::read_to_string(&notify_log).expect("WARN desktop notify should fire");
    assert!(notify_txt.contains("PulseApp"));
    assert!(notify_txt.contains("nonexistent-pulse.sock"));
}

#[tokio::test]
async fn test_connect_with_timeout_fails_fast_on_unresponsive_udp_peer() {
    let dir = TempDirGuard::new("qwp-connect-timeout");
    let certs_dir = dir.path().join("certs");
    std::fs::create_dir_all(&certs_dir).unwrap();
    let certs = generate_keypair_files(&certs_dir, "quic-waypipe-server").unwrap();

    // Bind a raw UDP socket that reads nothing / sends no QUIC response.
    let blackhole = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let peer_addr = blackhole.local_addr().unwrap();

    let cli_cfg = build_client_config_with_settings(
        &certs.client_cert,
        &certs.client_key,
        &certs.server_cert,
        &NetworkProfile::from_preset(ProfilePreset::Wan).quic,
    )
    .unwrap();
    let endpoint = build_client_endpoint("127.0.0.1:0".parse().unwrap(), cli_cfg).unwrap();

    let started = std::time::Instant::now();
    let err = connect_with_timeout(
        &endpoint,
        peer_addr,
        "quic-waypipe-server",
        Duration::from_millis(250),
        "QUIC mTLS connection to server failed",
    )
    .await
    .unwrap_err();
    let elapsed = started.elapsed();

    assert!(
        elapsed < Duration::from_secs(2),
        "connect_with_timeout took too long: {elapsed:?}"
    );
    let msg = format!("{err:#}");
    assert!(
        msg.contains("QUIC mTLS connection to server failed"),
        "expected context message, got: {msg}"
    );
    assert!(
        msg.contains("connection timed out after 250ms"),
        "expected timeout detail, got: {msg}"
    );
}



