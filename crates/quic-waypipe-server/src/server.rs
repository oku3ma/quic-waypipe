use std::collections::{HashMap, HashSet};
use std::io::ErrorKind;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use quinn::{Connection, SendStream};
use tokio::net::{UnixListener, UnixStream};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinSet;
use tracing::{debug, error, info, warn};

use quic_waypipe_core::config::{
    create_private_dir_all, default_server_config_dir, resolve_server_cert_paths,
    SERVER_CERTS_DIR_NAME,
};
use quic_waypipe_core::constants::{
    CONTROL_STREAM_PRIORITY, DISPLAY_CORE_PRIORITY, PIPE_BULK_PRIORITY,
};
use quic_waypipe_core::control::{
    write_control_msg, AudioMode, BridgeMode, ControlMsg, ControlMsgReader, RemoteLogLevel,
    RuntimeParams, SessionInit, VideoErrorKind, VideoErrorSide,
};
use quic_waypipe_core::error_log::{record_error_log_and_stderr, ErrorLogLevel};
use quic_waypipe_core::profile::TransportProfileSpec;
use quic_waypipe_core::tls::{build_quic_server_crypto, build_server_config_from_crypto};
use quic_waypipe_core::transport::{apply_runtime_window_limits, build_server_endpoint};
use quic_waypipe_relay::audio::{
    bridge_audio_pulse_stream, decode_datagrams_to_pcm_queue, decode_quic_to_pcm_channel,
    encode_pcm_channel_to_quic_with_control, encode_pcm_queue_to_datagrams_with_control,
    spawn_pulse_playback_queue_with_err, spawn_pulse_playback_thread_with_err,
    spawn_pulse_record_queue_with_err, spawn_pulse_record_thread_with_err,
    write_audio_opus_dgram_header, write_audio_opus_header, write_audio_pulse_header,
    OpusRuntimeControl, ServerOpusVirtualAudio, ServerPulseProxy, OPUS_DGRAM_DIR_MIC,
    OPUS_DGRAM_DIR_SPEAKER,
};
use quic_waypipe_relay::bridge_v1::{bridge_uds_and_quic_v1, write_v1_channel_header};
use quic_waypipe_relay::bridge_v2::{
    bridge_uds_and_quic_v2_with_options, write_v2_lane_header, BridgeV2Options,
};
use quic_waypipe_relay::gpu::{
    check_video_hw_support, probe_vulkan_video_capabilities, VulkanVideoCapabilities,
};
use quic_waypipe_relay::runtime::{next_telemetry_tick, SocketCleanup};
use quic_waypipe_relay::telemetry::{TelemetrySample, TelemetrySampler};
use quic_waypipe_relay::waypipe_stderr::spawn_waypipe_stderr_monitor_with_logs;
use quic_waypipe_relay::wire::StreamLane;

use crate::cli::ServerCli;
use crate::desktop_scan::{
    load_remote_app_icon, remote_desktop_scan_dirs, remote_icon_scan_dirs, scan_desktop_directories,
};

static SESSION_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone)]
pub struct ServerOpts {
    pub listen: SocketAddr,
    pub cert: PathBuf,
    pub key: PathBuf,
    pub client_ca: PathBuf,
    pub waypipe_bin: PathBuf,
    pub socket_dir: PathBuf,
}

struct ActiveSessionEntry {
    conn: Connection,
    label: String,
}

struct ServerSharedState {
    endpoint: quinn::Endpoint,
    quic_crypto: Arc<quinn::crypto::rustls::QuicServerConfig>,
    current_transport: StdMutex<TransportProfileSpec>,
    active_sessions: StdMutex<HashMap<usize, ActiveSessionEntry>>,
}

fn session_label_from_command(command: &[String]) -> String {
    command
        .first()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .and_then(|s| Path::new(s).file_name().and_then(|n| n.to_str()))
        .filter(|s| !s.is_empty())
        .unwrap_or("app")
        .to_string()
}

struct ActiveSessionGuard {
    shared: Arc<ServerSharedState>,
    conn_id: usize,
}

impl Drop for ActiveSessionGuard {
    fn drop(&mut self) {
        if let Ok(mut map) = self.shared.active_sessions.lock() {
            map.remove(&self.conn_id);
        }
    }
}

struct DirCleanup(PathBuf);

impl Drop for DirCleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn is_valid_display_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && !name.contains("..")
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn resolve_and_validate_wayland_display(
    requested: Option<&str>,
    session_id: &str,
    socket_dir: &Path,
    session_sock_dir: &Path,
) -> Result<(String, PathBuf, PathBuf)> {
    let xdg_runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let effective_runtime = xdg_runtime
        .clone()
        .unwrap_or_else(|| session_sock_dir.to_path_buf());

    let (arg, sock_path) = match requested {
        None => {
            let name = format!("wayland-qwp-{session_id}");
            let sock = effective_runtime.join(&name);
            let arg = if xdg_runtime.is_some() {
                name
            } else {
                sock.to_string_lossy().into_owned()
            };
            (arg, sock)
        }
        Some(raw) => {
            if raw.is_empty()
                || raw.starts_with('-')
                || raw.contains("..")
                || raw.chars().any(|c| c.is_control() || c == '\\')
            {
                bail!("invalid Wayland display specification");
            }
            if !raw.contains('/') {
                if !is_valid_display_name(raw) {
                    bail!("invalid Wayland display name '{raw}'");
                }
                let sock = effective_runtime.join(raw);
                (raw.to_string(), sock)
            } else {
                let p = Path::new(raw);
                if !p.is_absolute()
                    || p.components()
                        .any(|c| matches!(c, std::path::Component::ParentDir))
                {
                    bail!("invalid Wayland display path '{raw}'");
                }
                let fname = p
                    .file_name()
                    .and_then(|s| s.to_str())
                    .ok_or_else(|| anyhow::anyhow!("invalid Wayland display filename"))?;
                if !is_valid_display_name(fname) {
                    bail!("invalid Wayland display filename '{fname}'");
                }
                let parent = p
                    .parent()
                    .ok_or_else(|| anyhow::anyhow!("invalid Wayland display parent directory"))?;
                let canon_parent = std::fs::canonicalize(parent).with_context(|| {
                    format!(
                        "Wayland display parent directory does not exist: {}",
                        parent.display()
                    )
                })?;
                let in_socket_dir = std::fs::canonicalize(socket_dir)
                    .map(|sd| canon_parent.starts_with(sd))
                    .unwrap_or(false);
                let in_xdg_runtime = xdg_runtime
                    .as_ref()
                    .and_then(|xd| std::fs::canonicalize(xd).ok())
                    .is_some_and(|xd| canon_parent.starts_with(xd));
                if !in_socket_dir && !in_xdg_runtime {
                    bail!(
                        "Wayland display path '{}' is outside allowed runtime/socket directories",
                        raw
                    );
                }
                (raw.to_string(), p.to_path_buf())
            }
        }
    };

    let mut lock_os = sock_path.as_os_str().to_os_string();
    lock_os.push(".lock");
    let lock_path = PathBuf::from(lock_os);
    Ok((arg, sock_path, lock_path))
}

async fn terminate_waypipe_group(child: &mut Child, pgid: Option<i32>) {
    if matches!(child.try_wait(), Ok(Some(_))) {
        return;
    }
    #[cfg(unix)]
    if let Some(pg) = pgid {
        unsafe {
            libc::kill(-pg, libc::SIGTERM);
        }
        if tokio::time::timeout(Duration::from_millis(1500), child.wait())
            .await
            .is_ok()
        {
            return;
        }
        unsafe {
            libc::kill(-pg, libc::SIGKILL);
        }
    }
    let _ = child.kill().await;
    let _ = child.wait().await;
}

/// Resolve CLI `quic-waypipe-server` arguments into concrete `ServerOpts` using provisioned server credentials.
pub fn resolve_server_opts(args: ServerCli) -> Result<ServerOpts> {
    let cfg_dir = args
        .config_dir
        .unwrap_or_else(default_server_config_dir);
    let (cert, key, client_ca) = resolve_server_cert_paths(&cfg_dir)?;
    Ok(ServerOpts {
        listen: args.listen,
        cert,
        key,
        client_ca,
        waypipe_bin: args.waypipe_bin,
        socket_dir: args.socket_dir,
    })
}

/// Run the QUIC relay server until shutdown or fatal endpoint error.
pub async fn run_server(opts: ServerOpts) -> Result<()> {
    run_server_with_ready(opts, None).await
}

fn server_error_log_dir(opts: &ServerOpts) -> PathBuf {
    if let Some(parent) = opts.cert.parent() {
        if parent.file_name().and_then(|n| n.to_str()) == Some(SERVER_CERTS_DIR_NAME) {
            if let Some(cfg_root) = parent.parent() {
                return cfg_root.to_path_buf();
            }
        }
        return parent.to_path_buf();
    }
    default_server_config_dir()
}

fn is_command_available(bin: &Path) -> bool {
    let raw = bin.to_string_lossy();
    if raw.trim().is_empty() {
        return false;
    }
    if bin.components().count() > 1 || raw.contains('/') {
        is_executable_file(bin)
    } else {
        find_in_path(&raw).is_some()
    }
}

/// Run the QUIC relay server and optionally signal the bound UDP address once ready.
pub async fn run_server_with_ready(
    opts: ServerOpts,
    ready_tx: Option<oneshot::Sender<SocketAddr>>,
) -> Result<()> {
    let error_log_dir = server_error_log_dir(&opts);
    if !is_command_available(&opts.waypipe_bin) {
        let msg = format!(
            "configured waypipe binary '{}' was not found or is not executable (install waypipe or pass --waypipe-bin)",
            opts.waypipe_bin.display()
        );
        warn!(waypipe_bin = %opts.waypipe_bin.display(), "{msg}");
        record_error_log_and_stderr(
            &error_log_dir,
            ErrorLogLevel::Warn,
            "server",
            "startup",
            "waypipe binary unavailable",
            &msg,
            None,
            None,
        );
    }

    let initial_spec = TransportProfileSpec::default();
    let quic_crypto = build_quic_server_crypto(&opts.cert, &opts.key, &opts.client_ca)?;
    let server_cfg = build_server_config_from_crypto(
        Arc::clone(&quic_crypto),
        &initial_spec.to_quic_settings(),
    )?;
    let endpoint = build_server_endpoint(server_cfg, opts.listen)?;
    let local_addr = endpoint
        .local_addr()
        .context("failed to query server local UDP address")?;
    info!(
        listen = %local_addr,
        profile = ?initial_spec.profile,
        congestion = ?initial_spec.congestion,
        "quic-waypipe-server listening"
    );
    if let Some(tx) = ready_tx {
        let _ = tx.send(local_addr);
    }

    let shared = Arc::new(ServerSharedState {
        endpoint: endpoint.clone(),
        quic_crypto,
        current_transport: StdMutex::new(initial_spec),
        active_sessions: StdMutex::new(HashMap::new()),
    });

    while let Some(incoming) = endpoint.accept().await {
        let opts_clone = opts.clone();
        let shared_clone = Arc::clone(&shared);
        let log_dir_clone = error_log_dir.clone();
        tokio::spawn(async move {
            let remote = incoming.remote_address();
            match incoming.await {
                Ok(conn) => {
                    info!(%remote, "accepted mTLS QUIC client connection");
                    if let Err(err) = handle_server_connection(conn, opts_clone, shared_clone).await
                    {
                        warn!(%remote, error = %err, "server session ended with error");
                    }
                }
                Err(err) => {
                    let msg = format!("QUIC handshake failed from {remote}: {err}");
                    warn!(%remote, error = %err, "QUIC handshake failed");
                    record_error_log_and_stderr(
                        &log_dir_clone,
                        ErrorLogLevel::Warn,
                        "server",
                        "quic",
                        "QUIC handshake failed",
                        &msg,
                        None,
                        None,
                    );
                }
            }
        });
    }

    Ok(())
}

async fn send_error_and_wait_close(
    log_dir: &Path,
    conn: &Connection,
    ctrl_send: &mut SendStream,
    message: String,
) {
    record_error_log_and_stderr(
        log_dir,
        ErrorLogLevel::Error,
        "server",
        "session",
        "server session error",
        &message,
        None,
        None,
    );
    let _ = write_control_msg(ctrl_send, &ControlMsg::Error { message }).await;
    let _ = ctrl_send.finish();
    let _ = tokio::time::timeout(Duration::from_secs(3), conn.closed()).await;
}

async fn handle_server_connection(
    conn: Connection,
    opts: ServerOpts,
    shared: Arc<ServerSharedState>,
) -> Result<()> {
    let error_log_dir = server_error_log_dir(&opts);
    let (mut ctrl_send, mut ctrl_recv) = conn
        .accept_bi()
        .await
        .context("failed accepting control stream from client")?;
    let _ = ctrl_send.set_priority(CONTROL_STREAM_PRIORITY);
    let mut ctrl_reader = ControlMsgReader::new();

    let init = loop {
        match ctrl_reader.read_next(&mut ctrl_recv).await? {
            Some(ControlMsg::ConfigureServerTransport {
                profile,
                congestion,
                force_reset_sessions,
            }) => {
                enum ReconfigureOutcome {
                    Matched,
                    NeedsConfirmation {
                        current: TransportProfileSpec,
                        active_count: usize,
                        active_labels: Vec<String>,
                    },
                    Updated {
                        prev: TransportProfileSpec,
                        reset_sessions_count: usize,
                    },
                    Failed(anyhow::Error),
                }
                let desired = TransportProfileSpec {
                    profile,
                    congestion,
                };
                let outcome = {
                    let mut current = shared
                        .current_transport
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    if *current == desired {
                        ReconfigureOutcome::Matched
                    } else {
                        let others: Vec<ActiveSessionEntry> = {
                            let sessions = shared
                                .active_sessions
                                .lock()
                                .unwrap_or_else(|e| e.into_inner());
                            sessions
                                .iter()
                                .filter(|(&id, _)| id != conn.stable_id())
                                .map(|(_, entry)| ActiveSessionEntry {
                                    conn: entry.conn.clone(),
                                    label: entry.label.clone(),
                                })
                                .collect()
                        };
                        if !others.is_empty() && !force_reset_sessions {
                            let active_count = others.len();
                            let mut active_labels: Vec<String> =
                                others.into_iter().map(|e| e.label).collect();
                            active_labels.sort();
                            ReconfigureOutcome::NeedsConfirmation {
                                current: *current,
                                active_count,
                                active_labels,
                            }
                        } else {
                            match build_server_config_from_crypto(
                                Arc::clone(&shared.quic_crypto),
                                &desired.to_quic_settings(),
                            ) {
                                Ok(new_cfg) => {
                                    shared.endpoint.set_server_config(Some(new_cfg));
                                    let prev = *current;
                                    *current = desired;
                                    drop(current);
                                    let reset_sessions_count = others.len();
                                    for other in others {
                                        other.conn.close(
                                            2u32.into(),
                                            b"server transport profile reconfigured",
                                        );
                                    }
                                    ReconfigureOutcome::Updated {
                                        prev,
                                        reset_sessions_count,
                                    }
                                }
                                Err(err) => ReconfigureOutcome::Failed(err),
                            }
                        }
                    }
                };
                match outcome {
                    ReconfigureOutcome::Matched => {
                        write_control_msg(
                            &mut ctrl_send,
                            &ControlMsg::ConfigureServerTransportAck {
                                reconnect_required: false,
                                applied_profile: desired.profile,
                                applied_congestion: desired.congestion,
                                reset_sessions_count: 0,
                                confirmation_required: false,
                                active_sessions_count: 0,
                                active_session_labels: Vec::new(),
                            },
                        )
                        .await?;
                    }
                    ReconfigureOutcome::NeedsConfirmation {
                        current,
                        active_count,
                        active_labels,
                    } => {
                        info!(
                            current_profile = ?current.profile,
                            current_congestion = ?current.congestion,
                            desired_profile = ?desired.profile,
                            desired_congestion = ?desired.congestion,
                            active_count,
                            ?active_labels,
                            "server transport reconfigure requires confirmation due to active sessions"
                        );
                        write_control_msg(
                            &mut ctrl_send,
                            &ControlMsg::ConfigureServerTransportAck {
                                reconnect_required: false,
                                applied_profile: current.profile,
                                applied_congestion: current.congestion,
                                reset_sessions_count: 0,
                                confirmation_required: true,
                                active_sessions_count: active_count,
                                active_session_labels: active_labels,
                            },
                        )
                        .await?;
                    }
                    ReconfigureOutcome::Updated {
                        prev,
                        reset_sessions_count,
                    } => {
                        info!(
                            prev_profile = ?prev.profile,
                            prev_congestion = ?prev.congestion,
                            new_profile = ?desired.profile,
                            new_congestion = ?desired.congestion,
                            reset_sessions_count,
                            "reconfigured server QUIC transport profile at client request"
                        );
                        write_control_msg(
                            &mut ctrl_send,
                            &ControlMsg::ConfigureServerTransportAck {
                                reconnect_required: true,
                                applied_profile: desired.profile,
                                applied_congestion: desired.congestion,
                                reset_sessions_count,
                                confirmation_required: false,
                                active_sessions_count: 0,
                                active_session_labels: Vec::new(),
                            },
                        )
                        .await?;
                        let _ = ctrl_send.finish();
                        let _ = tokio::time::timeout(Duration::from_secs(3), conn.closed()).await;
                        return Ok(());
                    }
                    ReconfigureOutcome::Failed(err) => {
                        let msg = format!("failed building requested QUIC transport config: {err:#}");
                        send_error_and_wait_close(&error_log_dir, &conn, &mut ctrl_send, msg).await;
                        return Err(err);
                    }
                }
            }
            Some(ControlMsg::GetActiveSessionsRequest) => {
                let (count, mut labels) = {
                    let sessions = shared
                        .active_sessions
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    let labels: Vec<String> = sessions
                        .iter()
                        .filter(|(&id, _)| id != conn.stable_id())
                        .map(|(_, entry)| entry.label.clone())
                        .collect();
                    (labels.len(), labels)
                };
                labels.sort();
                write_control_msg(
                    &mut ctrl_send,
                    &ControlMsg::GetActiveSessionsResponse { count, labels },
                )
                .await?;
                let _ = ctrl_send.finish();
                let _ = tokio::time::timeout(Duration::from_secs(3), conn.closed()).await;
                return Ok(());
            }
            Some(ControlMsg::Ping(nonce)) => {
                write_control_msg(&mut ctrl_send, &ControlMsg::Pong(nonce)).await?;
            }
            Some(ControlMsg::ListAppsRequest) => {
                let apps = match tokio::task::spawn_blocking(|| {
                    let dirs = remote_desktop_scan_dirs();
                    scan_desktop_directories(&dirs)
                })
                .await
                {
                    Ok(apps) => apps,
                    Err(err) => {
                        let msg = format!("desktop scan task panicked: {err}");
                        send_error_and_wait_close(&error_log_dir, &conn, &mut ctrl_send, msg).await;
                        return Err(anyhow::Error::new(err).context("desktop scan task panicked"));
                    }
                };
                write_control_msg(&mut ctrl_send, &ControlMsg::ListAppsResponse { apps }).await?;
                let _ = ctrl_send.finish();
                let _ = tokio::time::timeout(Duration::from_secs(3), conn.closed()).await;
                return Ok(());
            }
            Some(ControlMsg::FetchAppIconRequest { app_id }) => {
                let icon = match tokio::task::spawn_blocking(move || {
                    let dirs = remote_desktop_scan_dirs();
                    let apps = scan_desktop_directories(&dirs);
                    let icon_dirs = remote_icon_scan_dirs();
                    apps.into_iter()
                        .find(|a| a.id == app_id)
                        .and_then(|a| a.icon)
                        .and_then(|spec| load_remote_app_icon(&spec, &icon_dirs))
                })
                .await
                {
                    Ok(icon) => icon,
                    Err(err) => {
                        let msg = format!("desktop icon scan task panicked: {err}");
                        send_error_and_wait_close(&error_log_dir, &conn, &mut ctrl_send, msg).await;
                        return Err(anyhow::Error::new(err).context("desktop icon scan task panicked"));
                    }
                };
                write_control_msg(&mut ctrl_send, &ControlMsg::FetchAppIconResponse { icon })
                    .await?;
                let _ = ctrl_send.finish();
                let _ = tokio::time::timeout(Duration::from_secs(3), conn.closed()).await;
                return Ok(());
            }
            Some(ControlMsg::Init(init)) => break *init,
            other => {
                let msg = format!("expected ControlMsg::Init or probe, got {other:?}");
                send_error_and_wait_close(&error_log_dir, &conn, &mut ctrl_send, msg.clone()).await;
                bail!("{msg}");
            }
        }
    };

    if init.command.is_empty() {
        let msg = "remote command must not be empty".to_string();
        send_error_and_wait_close(&error_log_dir, &conn, &mut ctrl_send, msg.clone()).await;
        bail!("{msg}");
    }

    if init.xwayland && !has_xwayland_satellite() {
        let msg = "xwayland-satellite is not installed on the remote host (required when --xwayland is enabled)".to_string();
        send_error_and_wait_close(&error_log_dir, &conn, &mut ctrl_send, msg.clone()).await;
        bail!("{msg}");
    }

    let resolved_command = match resolve_remote_command(&init.command, &opts.waypipe_bin) {
        Ok(cmd) => cmd,
        Err(err) => {
            send_error_and_wait_close(&error_log_dir, &conn, &mut ctrl_send, format!("{err:#}")).await;
            return Err(err);
        }
    };

    let session_label = session_label_from_command(&init.command);
    {
        let mut sessions = shared
            .active_sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        sessions.insert(
            conn.stable_id(),
            ActiveSessionEntry {
                conn: conn.clone(),
                label: session_label,
            },
        );
    }
    let _active_session_guard = ActiveSessionGuard {
        shared: Arc::clone(&shared),
        conn_id: conn.stable_id(),
    };

    let initial_runtime = RuntimeParams::from_session_init(&init);
    apply_runtime_window_limits(
        &conn,
        initial_runtime.send_window_bytes,
        initial_runtime.receive_window_bytes,
    );

    let seq = SESSION_COUNTER.fetch_add(1, Ordering::Relaxed);
    let session_id = format!("{}-{seq}", std::process::id());
    if let Err(err) = std::fs::create_dir_all(&opts.socket_dir).with_context(|| {
        format!(
            "failed to create socket directory {}",
            opts.socket_dir.display()
        )
    }) {
        send_error_and_wait_close(&error_log_dir, &conn, &mut ctrl_send, format!("{err:#}")).await;
        return Err(err);
    }

    let session_sock_dir = opts.socket_dir.join(format!("s-{session_id}"));
    if let Err(err) = create_private_dir_all(&session_sock_dir) {
        send_error_and_wait_close(&error_log_dir, &conn, &mut ctrl_send, format!("{err:#}")).await;
        return Err(err);
    }
    let _session_dir_guard = DirCleanup(session_sock_dir.clone());

    let server_sock_path = session_sock_dir.join("waypipe.sock");
    let _ = std::fs::remove_file(&server_sock_path);
    let _sock_guard = SocketCleanup(server_sock_path.clone());

    let uds_listener = match UnixListener::bind(&server_sock_path).with_context(|| {
        format!(
            "failed to bind server UDS at {}",
            server_sock_path.display()
        )
    }) {
        Ok(listener) => listener,
        Err(err) => {
            send_error_and_wait_close(&error_log_dir, &conn, &mut ctrl_send, format!("{err:#}")).await;
            return Err(err);
        }
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(err) = std::fs::set_permissions(
            &server_sock_path,
            std::fs::Permissions::from_mode(0o600),
        )
        .with_context(|| {
            format!(
                "failed to set 0o600 permissions on server UDS {}",
                server_sock_path.display()
            )
        }) {
            send_error_and_wait_close(&error_log_dir, &conn, &mut ctrl_send, format!("{err:#}")).await;
            return Err(err);
        }
    }

    let (wayland_display, wayland_sock_path, wayland_lock_path) =
        match resolve_and_validate_wayland_display(
            init.display.as_deref(),
            &session_id,
            &opts.socket_dir,
            &session_sock_dir,
        ) {
            Ok(resolved) => resolved,
            Err(err) => {
                send_error_and_wait_close(&error_log_dir, &conn, &mut ctrl_send, format!("{err:#}")).await;
                return Err(err);
            }
        };
    if init.display.is_none() {
        let _ = std::fs::remove_file(&wayland_sock_path);
        let _ = std::fs::remove_file(&wayland_lock_path);
    }
    let _wl_sock_guard = SocketCleanup(wayland_sock_path);
    let _wl_lock_guard = SocketCleanup(wayland_lock_path);

    let mut audio_envs: Vec<(String, String)> = Vec::new();
    let mut pulse_proxy: Option<ServerPulseProxy> = None;
    let mut opus_virtual: Option<ServerOpusVirtualAudio> = None;

    match init.audio {
        AudioMode::None => {}
        AudioMode::Pulse => {
            match ServerPulseProxy::new(
                &session_sock_dir,
                &session_id,
                init.pulse_cookie.as_deref(),
            ) {
                Ok(proxy) => {
                    audio_envs.push(("PULSE_SERVER".to_string(), proxy.pulse_server_env()));
                    if let Some(ref cookie_path) = proxy.cookie_path {
                        audio_envs.push((
                            "PULSE_COOKIE".to_string(),
                            cookie_path.to_string_lossy().into_owned(),
                        ));
                    }
                    pulse_proxy = Some(proxy);
                }
                Err(err) => {
                    send_error_and_wait_close(&error_log_dir, &conn, &mut ctrl_send, format!("{err:#}")).await;
                    return Err(err);
                }
            }
        }
        AudioMode::Opus => {
            let sid = session_id.clone();
            let enable_mic = init.audio_mic;
            let va_res = match tokio::task::spawn_blocking(move || {
                ServerOpusVirtualAudio::new(&sid, enable_mic)
            })
            .await
            {
                Ok(res) => res,
                Err(err) => {
                    let msg = format!("ServerOpusVirtualAudio setup task panicked: {err}");
                    send_error_and_wait_close(&error_log_dir, &conn, &mut ctrl_send, msg).await;
                    return Err(anyhow::Error::new(err).context("ServerOpusVirtualAudio setup task panicked"));
                }
            };
            match va_res {
                Ok(va) => {
                    audio_envs.push(("PULSE_SINK".to_string(), va.sink_name.clone()));
                    if let Some(ref mic_src) = va.mic_source_name {
                        audio_envs.push(("PULSE_SOURCE".to_string(), mic_src.clone()));
                    }
                    opus_virtual = Some(va);
                }
                Err(err) => {
                    send_error_and_wait_close(&error_log_dir, &conn, &mut ctrl_send, format!("{err:#}")).await;
                    return Err(err);
                }
            }
        }
    }

    let (gpu_caps, server_no_gpu) = if init.no_gpu {
        (VulkanVideoCapabilities::default(), true)
    } else {
        let caps = tokio::task::spawn_blocking(probe_vulkan_video_capabilities)
            .await
            .unwrap_or_default();
        if !caps.has_dmabuf_gpu {
            info!("server host lacks usable Vulkan/DRM DMABUF device; auto-enabling --no-gpu for waypipe server");
            (caps, true)
        } else {
            (caps, false)
        }
    };

    let effective_video = resolve_effective_video(&init, server_no_gpu).map(str::to_string);
    let video_expected = effective_video.is_some();
    let precheck_hw_err = if !server_no_gpu {
        effective_video
            .as_deref()
            .and_then(|v| check_video_hw_support(v, VideoErrorSide::Server, gpu_caps))
    } else {
        None
    };

    let mut child = match spawn_waypipe_server(
        &opts.waypipe_bin,
        &server_sock_path,
        &wayland_display,
        &init,
        &resolved_command,
        server_no_gpu,
        effective_video.as_deref(),
        &audio_envs,
    ) {
        Ok(child) => child,
        Err(err) => {
            if let Some(va) = opus_virtual.take() {
                let _ = tokio::task::spawn_blocking(move || drop(va)).await;
            }
            send_error_and_wait_close(&error_log_dir, &conn, &mut ctrl_send, format!("{err:#}")).await;
            return Err(err);
        }
    };
    let child_pgid: Option<i32> = child.id().and_then(|pid| i32::try_from(pid).ok());
    let (video_err_tx, mut video_err_rx) = mpsc::channel::<(VideoErrorKind, String)>(16);
    let (remote_log_tx, mut remote_log_rx) =
        mpsc::channel::<(RemoteLogLevel, String, String)>(32);
    let stderr_monitor_task = child.stderr.take().map(|stderr| {
        spawn_waypipe_stderr_monitor_with_logs(
            stderr,
            video_err_tx,
            init.forward_remote_logs.then_some(remote_log_tx),
        )
    });

    info!(
        %session_id,
        wayland_display = %wayland_display,
        sock = %server_sock_path.display(),
        mode = ?init.mode,
        compress = %init.compress,
        video = ?effective_video,
        no_gpu = server_no_gpu,
        threads = ?init.threads,
        send_window_kb = initial_runtime.send_window_bytes / 1024,
        recv_window_kb = initial_runtime.receive_window_bytes / 1024,
        audio = ?init.audio,
        audio_mic = init.audio_mic,
        cmd = ?init.command,
        "spawned single waypipe server for session"
    );

    if let Err(err) = write_control_msg(
        &mut ctrl_send,
        &ControlMsg::Ready {
            session_id: session_id.clone(),
            wayland_display,
        },
    )
    .await
    {
        terminate_waypipe_group(&mut child, child_pgid).await;
        if let Some(handle) = stderr_monitor_task {
            let _ = tokio::time::timeout(Duration::from_millis(500), handle).await;
        }
        if let Some(va) = opus_virtual.take() {
            let _ = tokio::task::spawn_blocking(move || drop(va)).await;
        }
        return Err(err);
    }

    let (ctrl_urgent_tx, mut ctrl_urgent_rx) = mpsc::channel::<ControlMsg>(16);
    if init.forward_remote_logs {
        if !init.no_gpu && server_no_gpu {
            let msg =
                "server host lacks usable Vulkan/DRM DMABUF device; auto-enabled --no-gpu".to_string();
            record_error_log_and_stderr(
                &error_log_dir,
                ErrorLogLevel::Warn,
                "server",
                "gpu",
                "server --no-gpu auto-enabled",
                &msg,
                None,
                None,
            );
            let _ = ctrl_urgent_tx.try_send(ControlMsg::RemoteLog {
                level: RemoteLogLevel::Warn,
                source: "video-config".to_string(),
                message: msg,
            });
        }
        if init.no_gpu
            && init.video_explicit
            && init
                .video
                .as_deref()
                .is_some_and(|v| !v.trim().eq_ignore_ascii_case("none"))
        {
            let video_val = init.video.as_deref().unwrap_or("");
            let msg = format!(
                "--no-gpu is active while --video '{video_val}' is explicitly configured; video encoding requires DMABUF/GPU"
            );
            record_error_log_and_stderr(
                &error_log_dir,
                ErrorLogLevel::Warn,
                "server",
                "video",
                "--no-gpu with explicit --video",
                &msg,
                None,
                None,
            );
            let _ = ctrl_urgent_tx.try_send(ControlMsg::RemoteLog {
                level: RemoteLogLevel::Warn,
                source: "video-config".to_string(),
                message: msg,
            });
        }
    }
    let mut forwarded_error_logs: usize = 0;
    if let Some(detail) = precheck_hw_err {
        warn!(%session_id, %detail, "server GPU lacks requested hardware video encoding");
        record_error_log_and_stderr(
            &error_log_dir,
            ErrorLogLevel::Error,
            "server",
            "video",
            "server video hardware unsupported",
            &detail,
            None,
            None,
        );
        if let Err(err) = ctrl_urgent_tx.try_send(ControlMsg::VideoErrorDetected {
            side: VideoErrorSide::Server,
            kind: VideoErrorKind::HwUnsupported,
            detail,
        }) {
            warn!(%session_id, error = %err, "dropped VideoErrorDetected control message");
        } else {
            forwarded_error_logs += 1;
        }
    }
    let ctrl_conn = conn.clone();
    let ctrl_writer_task = tokio::spawn(async move {
        while let Some(msg) = ctrl_urgent_rx.recv().await {
            let t0 = Instant::now();
            if let Err(err) = write_control_msg(&mut ctrl_send, &msg).await {
                debug!(error = %err, "server control writer ended");
                break;
            }
            let write_ms = t0.elapsed().as_millis();
            if write_ms >= 100 {
                let st = ctrl_conn.stats();
                warn!(
                    write_ms = write_ms as u64,
                    rtt_ms = st.path.rtt.as_millis() as u64,
                    cwnd = st.path.cwnd,
                    lost_packets = st.path.lost_packets,
                    congestion_events = st.path.congestion_events,
                    "slow server ControlMsg write"
                );
            }
        }
        ctrl_send
    });

    let mut channel_seq: u64 = 0;
    let mut bridge_tasks = JoinSet::new();
    let mut audio_tasks = JoinSet::new();
    let mut audio_stop_flags: Vec<Arc<AtomicBool>> = Vec::new();
    let (audio_err_tx, mut audio_err_rx) = mpsc::channel::<String>(16);
    let mut seen_audio_errors: HashSet<String> = HashSet::new();
    let mode = init.mode;
    let shared_bulk_threshold = Arc::new(AtomicUsize::new(
        initial_runtime.bulk_threshold_kb.saturating_mul(1024),
    ));
    let (_lane_prio_tx, lane_prio_rx) = watch::channel(initial_runtime.lane_priorities);
    let initial_opus_ctrl = OpusRuntimeControl {
        bitrate_kbps: initial_runtime.audio_bitrate_kbps,
        packet_loss_perc: initial_runtime.audio_fec_loss_perc,
        dtx: initial_runtime.audio_dtx,
    };
    let (_opus_prio_tx, opus_prio_rx) = watch::channel(initial_runtime.audio_priority);

    let opus_setup_res: Result<()> = async {
        if let Some(ref va) = opus_virtual {
            let (mut opus_send, opus_recv) = conn
                .open_bi()
                .await
                .context("failed opening Audio Method B Opus stream")?;
            let rtt_ms = conn.rtt().as_secs_f64() * 1000.0;
            let use_dgram = conn.max_datagram_size().is_some_and(|m| m >= 512)
                && (initial_runtime.audio_fec_loss_perc > 0 || rtt_ms >= 20.0);
            if use_dgram {
                write_audio_opus_dgram_header(&mut opus_send, init.audio_mic).await?;
                let (spk_q, spk_stop) = spawn_pulse_record_queue_with_err(
                    Some(va.sink_monitor.clone()),
                    "qwp-server-speaker-cap",
                    Some(audio_err_tx.clone()),
                );
                audio_stop_flags.push(spk_stop);
                let conn_tx = conn.clone();
                audio_tasks.spawn(async move {
                    if let Err(err) = encode_pcm_queue_to_datagrams_with_control(
                        conn_tx,
                        opus_send,
                        OPUS_DGRAM_DIR_SPEAKER,
                        spk_q,
                        initial_opus_ctrl,
                        false,
                        None,
                    )
                    .await
                    {
                        debug!(error = %err, "server Opus speaker datagram stream ended");
                    }
                });

                if init.audio_mic {
                    let (mic_q, mic_stop) = spawn_pulse_playback_queue_with_err(
                        va.mic_sink_name.clone(),
                        "qwp-server-mic-play",
                        Some(audio_err_tx.clone()),
                    );
                    audio_stop_flags.push(mic_stop);
                    let conn_rx = conn.clone();
                    audio_tasks.spawn(async move {
                        if let Err(err) = decode_datagrams_to_pcm_queue(
                            conn_rx,
                            opus_recv,
                            OPUS_DGRAM_DIR_MIC,
                            mic_q,
                        )
                        .await
                        {
                            debug!(error = %err, "server Opus mic datagram stream ended");
                        }
                    });
                }
            } else {
                write_audio_opus_header(&mut opus_send, init.audio_mic).await?;

                let (spk_rx, spk_stop) = spawn_pulse_record_thread_with_err(
                    Some(va.sink_monitor.clone()),
                    "qwp-server-speaker-cap",
                    Some(audio_err_tx.clone()),
                );
                audio_stop_flags.push(spk_stop);
                let opus_prio_clone = opus_prio_rx.clone();
                audio_tasks.spawn(async move {
                    if let Err(err) = encode_pcm_channel_to_quic_with_control(
                        spk_rx,
                        opus_send,
                        initial_opus_ctrl,
                        false,
                        None,
                        Some(opus_prio_clone),
                    )
                    .await
                    {
                        debug!(error = %err, "server Opus speaker stream ended");
                    }
                });

                if init.audio_mic {
                    let (mic_tx, mic_stop) = spawn_pulse_playback_thread_with_err(
                        va.mic_sink_name.clone(),
                        "qwp-server-mic-play",
                        Some(audio_err_tx.clone()),
                    );
                    audio_stop_flags.push(mic_stop);
                    audio_tasks.spawn(async move {
                        if let Err(err) = decode_quic_to_pcm_channel(opus_recv, mic_tx).await {
                            debug!(error = %err, "server Opus mic stream ended");
                        }
                    });
                }
            }
        }
        Ok(())
    }
    .await;

    if let Err(err) = opus_setup_res {
        let msg = format!("failed setting up server Opus audio stream: {err:#}");
        record_error_log_and_stderr(
            &error_log_dir,
            ErrorLogLevel::Error,
            "server",
            "audio",
            "server Opus setup failed",
            &msg,
            None,
            None,
        );
        for flag in &audio_stop_flags {
            flag.store(true, Ordering::Relaxed);
        }
        audio_tasks.abort_all();
        terminate_waypipe_group(&mut child, child_pgid).await;
        if let Some(handle) = stderr_monitor_task {
            let _ = tokio::time::timeout(Duration::from_millis(500), handle).await;
        }
        if let Some(va) = opus_virtual.take() {
            let _ = tokio::task::spawn_blocking(move || drop(va)).await;
        }
        let _ = tokio::time::timeout(
            Duration::from_secs(2),
            ctrl_urgent_tx.send(ControlMsg::Error { message: msg }),
        )
        .await;
        drop(ctrl_urgent_tx);
        if let Ok(Ok(mut ctrl_send)) =
            tokio::time::timeout(Duration::from_secs(2), ctrl_writer_task).await
        {
            let _ = ctrl_send.finish();
        }
        let _ = tokio::time::timeout(Duration::from_secs(3), conn.closed()).await;
        return Err(err);
    }

    let mut telemetry_sampler = TelemetrySampler::new(&conn);
    let mut telemetry_interval = tokio::time::interval(Duration::from_secs(1));
    telemetry_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    telemetry_interval.tick().await;
    let mut last_telemetry_sent_pkts = conn.stats().path.sent_packets;
    let mut idle_telemetry_ticks: u8 = 0;
    let mut prev_tele_sample: Option<TelemetrySample> = None;
    let (video_inactive_tx, mut video_inactive_rx) = mpsc::channel::<u64>(4);
    let mut video_inactive_sent = false;

    let exit_code: i32 = loop {
        tokio::select! {
            accept_res = uds_listener.accept() => {
                match accept_res {
                    Ok((uds, _)) => {
                        channel_seq += 1;
                        let ch_id = channel_seq;
                        let conn_clone = conn.clone();
                        let bulk_clone = Arc::clone(&shared_bulk_threshold);
                        let prio_rx_clone = lane_prio_rx.clone();
                        let vid_tx = video_expected.then(|| video_inactive_tx.clone());
                        debug!(%session_id, channel_id = ch_id, ?mode, "waypipe server opened UDS channel");
                        bridge_tasks.spawn(async move {
                            if let Err(err) = run_server_channel(
                                conn_clone.clone(),
                                uds,
                                ch_id,
                                mode,
                                bulk_clone,
                                prio_rx_clone,
                                video_expected,
                                vid_tx,
                            ).await {
                                let st = conn_clone.stats();
                                warn!(
                                    channel_id = ch_id,
                                    error = %format!("{err:#}"),
                                    rtt_ms = st.path.rtt.as_millis() as u64,
                                    cwnd = st.path.cwnd,
                                    lost_packets = st.path.lost_packets,
                                    congestion_events = st.path.congestion_events,
                                    "server bridge channel ended"
                                );
                            }
                        });
                    }
                    Err(err) => {
                        let msg = format!("server UDS accept error: {err}");
                        error!(%session_id, error = %err, "server UDS accept error");
                        record_error_log_and_stderr(
                            &error_log_dir,
                            ErrorLogLevel::Error,
                            "server",
                            "uds",
                            "server UDS accept error",
                            &msg,
                            None,
                            None,
                        );
                        if init.forward_remote_logs
                            && ctrl_urgent_tx
                                .try_send(ControlMsg::RemoteLog {
                                    level: RemoteLogLevel::Error,
                                    source: "server".to_string(),
                                    message: msg,
                                })
                                .is_ok()
                        {
                            forwarded_error_logs += 1;
                        }
                        break 1;
                    }
                }
            }
            pulse_accept_res = accept_pulse_proxy(pulse_proxy.as_ref()) => {
                match pulse_accept_res {
                    Ok(uds) => {
                        channel_seq += 1;
                        let ch_id = channel_seq;
                        let conn_clone = conn.clone();
                        debug!(%session_id, audio_channel_id = ch_id, "remote app opened PulseAudio UDS channel");
                        bridge_tasks.spawn(async move {
                            match conn_clone.open_bi().await {
                                Ok((mut send, recv)) => {
                                    if let Err(err) = write_audio_pulse_header(&mut send, ch_id).await {
                                        debug!(audio_channel_id = ch_id, error = %err, "failed writing audio header");
                                        return;
                                    }
                                    if let Err(err) = bridge_audio_pulse_stream(uds, send, recv).await {
                                        debug!(audio_channel_id = ch_id, error = %err, "server PulseAudio bridge ended");
                                    }
                                }
                                Err(err) => {
                                    debug!(audio_channel_id = ch_id, error = %err, "failed opening PulseAudio QUIC BiStream");
                                }
                            }
                        });
                    }
                    Err(err) => {
                        let msg = format!("server PulseAudio UDS accept error: {err}");
                        error!(%session_id, error = %err, "server PulseAudio UDS accept error");
                        record_error_log_and_stderr(
                            &error_log_dir,
                            ErrorLogLevel::Error,
                            "server",
                            "audio",
                            "server PulseAudio UDS accept error",
                            &msg,
                            None,
                            None,
                        );
                        if init.forward_remote_logs
                            && ctrl_urgent_tx
                                .try_send(ControlMsg::RemoteLog {
                                    level: RemoteLogLevel::Error,
                                    source: "audio".to_string(),
                                    message: msg,
                                })
                                .is_ok()
                        {
                            forwarded_error_logs += 1;
                        }
                        break 1;
                    }
                }
            }
            wait_res = child.wait() => {
                let code = match wait_res {
                    Ok(status) => status.code().unwrap_or(1),
                    Err(err) => {
                        error!(%session_id, error = %err, "failed waiting on waypipe server");
                        1
                    }
                };
                info!(%session_id, exit_code = code, "waypipe server exited");
                break code;
            }
            ctrl_res = ctrl_reader.read_next(&mut ctrl_recv) => {
                match ctrl_res {
                    Ok(Some(ControlMsg::Ping(nonce))) => {
                        if let Err(err) = ctrl_urgent_tx.try_send(ControlMsg::Pong(nonce)) {
                            warn!(%session_id, error = %err, "dropped Pong control message");
                        }
                    }
                    Ok(Some(_)) => {}
                    Ok(None) | Err(_) => {
                        info!(%session_id, "client disconnected control stream, terminating waypipe server");
                        terminate_waypipe_group(&mut child, child_pgid).await;
                        break 0;
                    }
                }
            }
            _ = next_telemetry_tick(&mut telemetry_interval, tracing::enabled!(tracing::Level::DEBUG)) => {
                let sample = telemetry_sampler.sample(&conn);
                let delta_sent = sample.sent_packets.saturating_sub(last_telemetry_sent_pkts);
                last_telemetry_sent_pkts = sample.sent_packets;
                let emit_now = if delta_sent == 0 {
                    idle_telemetry_ticks = idle_telemetry_ticks.saturating_add(1);
                    if idle_telemetry_ticks >= 5 {
                        idle_telemetry_ticks = 0;
                        true
                    } else {
                        false
                    }
                } else {
                    idle_telemetry_ticks = 0;
                    true
                };
                if emit_now {
                    if let Some(prev) = prev_tele_sample {
                        if delta_sent > 0 {
                            let d_blocked = sample.data_blocked.saturating_sub(prev.data_blocked);
                            let d_sblocked = sample.stream_data_blocked.saturating_sub(prev.stream_data_blocked);
                            let d_tx_dgrams = sample.udp_tx_datagrams.saturating_sub(prev.udp_tx_datagrams);
                            let d_tx_ios = sample.udp_tx_ios.saturating_sub(prev.udp_tx_ios);
                            let gso_batch = if d_tx_ios > 0 {
                                d_tx_dgrams as f64 / d_tx_ios as f64
                            } else {
                                0.0
                            };
                            let queuing_delay_ms = sample.rtt_us.saturating_sub(sample.min_rtt_us) as f64 / 1000.0;
                            debug!(
                                %session_id,
                                rtt_ms = format_args!("{:.2}", sample.rtt_us as f64 / 1000.0),
                                queuing_delay_ms = format_args!("{queuing_delay_ms:.2}"),
                                cwnd_kb = sample.cwnd_bytes / 1024,
                                tx_mbps = format_args!("{:.2}", sample.tx_bps as f64 / 1_000_000.0),
                                data_blocked_delta = d_blocked,
                                stream_data_blocked_delta = d_sblocked,
                                gso_batch = format_args!("{gso_batch:.2}"),
                                current_mtu = sample.current_mtu,
                                "server QUIC telemetry metrics"
                            );
                        }
                    }
                    prev_tele_sample = Some(sample);
                }
            }
            Some((kind, detail)) = video_err_rx.recv() => {
                warn!(%session_id, ?kind, %detail, "waypipe server reported video error");
                record_error_log_and_stderr(
                    &error_log_dir,
                    ErrorLogLevel::Error,
                    "server",
                    "video",
                    "waypipe server video error",
                    &detail,
                    None,
                    None,
                );
                if let Err(err) = ctrl_urgent_tx.try_send(ControlMsg::VideoErrorDetected {
                    side: VideoErrorSide::Server,
                    kind,
                    detail,
                }) {
                    warn!(%session_id, error = %err, "dropped VideoErrorDetected control message");
                } else {
                    forwarded_error_logs += 1;
                }
            }
            Some((level, source, message)) = remote_log_rx.recv(), if init.forward_remote_logs => {
                let err_lvl = match level {
                    RemoteLogLevel::Warn => ErrorLogLevel::Warn,
                    RemoteLogLevel::Error => ErrorLogLevel::Error,
                };
                record_error_log_and_stderr(
                    &error_log_dir,
                    err_lvl,
                    "server",
                    &source,
                    "waypipe server log",
                    &message,
                    None,
                    None,
                );
                if let Err(err) = ctrl_urgent_tx.try_send(ControlMsg::RemoteLog {
                    level,
                    source,
                    message,
                }) {
                    warn!(%session_id, error = %err, "dropped RemoteLog control message");
                } else if level == RemoteLogLevel::Error {
                    forwarded_error_logs += 1;
                }
            }
            Some(msg) = audio_err_rx.recv() => {
                if seen_audio_errors.insert(msg.clone()) {
                    record_error_log_and_stderr(
                        &error_log_dir,
                        ErrorLogLevel::Warn,
                        "server",
                        "audio",
                        "server audio stream warning",
                        &msg,
                        None,
                        None,
                    );
                    if init.forward_remote_logs {
                        let _ = ctrl_urgent_tx.try_send(ControlMsg::RemoteLog {
                            level: RemoteLogLevel::Warn,
                            source: "audio".to_string(),
                            message: msg,
                        });
                    }
                }
            }
            Some(buffer_bytes) = video_inactive_rx.recv(), if video_expected && !video_inactive_sent => {
                record_error_log_and_stderr(
                    &error_log_dir,
                    ErrorLogLevel::Warn,
                    "server",
                    "video",
                    "video encoding inactive",
                    &format!("0 video packets sent ({buffer_bytes} bytes compressed buffer fallback)"),
                    None,
                    None,
                );
                match ctrl_urgent_tx.try_send(ControlMsg::VideoInactiveDetected { buffer_bytes }) {
                    Ok(()) => {
                        video_inactive_sent = true;
                    }
                    Err(err) => {
                        warn!(%session_id, error = %err, "dropped VideoInactiveDetected control message");
                    }
                }
            }
            Some(_) = bridge_tasks.join_next(), if !bridge_tasks.is_empty() => {}
            Some(_) = audio_tasks.join_next(), if !audio_tasks.is_empty() => {}
        }
    };

    // Ensure waypipe server and any spawned GUI child processes in its process group are
    // terminated and reaped on every loop exit path (including UDS/Pulse accept errors).
    terminate_waypipe_group(&mut child, child_pgid).await;

    let tail_lines: Vec<String> = if let Some(handle) = stderr_monitor_task {
        tokio::time::timeout(Duration::from_millis(500), handle)
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    while let Ok((kind, detail)) = video_err_rx.try_recv() {
        warn!(%session_id, ?kind, %detail, "waypipe server reported video error");
        record_error_log_and_stderr(
            &error_log_dir,
            ErrorLogLevel::Error,
            "server",
            "video",
            "waypipe server video error",
            &detail,
            None,
            None,
        );
        if tokio::time::timeout(
            Duration::from_secs(1),
            ctrl_urgent_tx.send(ControlMsg::VideoErrorDetected {
                side: VideoErrorSide::Server,
                kind,
                detail,
            }),
        )
        .await
        .is_ok()
        {
            forwarded_error_logs += 1;
        }
    }
    if init.forward_remote_logs {
        while let Ok((level, source, message)) = remote_log_rx.try_recv() {
            let err_lvl = match level {
                RemoteLogLevel::Warn => ErrorLogLevel::Warn,
                RemoteLogLevel::Error => ErrorLogLevel::Error,
            };
            record_error_log_and_stderr(
                &error_log_dir,
                err_lvl,
                "server",
                &source,
                "waypipe server log",
                &message,
                None,
                None,
            );
            if tokio::time::timeout(
                Duration::from_secs(1),
                ctrl_urgent_tx.send(ControlMsg::RemoteLog {
                    level,
                    source,
                    message,
                }),
            )
            .await
            .is_ok()
                && level == RemoteLogLevel::Error
            {
                forwarded_error_logs += 1;
            }
        }
    }
    while let Ok(msg) = audio_err_rx.try_recv() {
        if seen_audio_errors.insert(msg.clone()) {
            record_error_log_and_stderr(
                &error_log_dir,
                ErrorLogLevel::Warn,
                "server",
                "audio",
                "server audio stream warning",
                &msg,
                None,
                None,
            );
            if init.forward_remote_logs {
                let _ = tokio::time::timeout(
                    Duration::from_secs(1),
                    ctrl_urgent_tx.send(ControlMsg::RemoteLog {
                        level: RemoteLogLevel::Warn,
                        source: "audio".to_string(),
                        message: msg,
                    }),
                )
                .await;
            }
        }
    }
    if exit_code != 0 && forwarded_error_logs == 0 && init.forward_remote_logs && !tail_lines.is_empty()
    {
        let fallback_msg = tail_lines.join(" | ");
        record_error_log_and_stderr(
            &error_log_dir,
            ErrorLogLevel::Error,
            "server",
            "waypipe-server",
            &format!("waypipe server exited with code {exit_code}"),
            &fallback_msg,
            None,
            None,
        );
        let _ = tokio::time::timeout(
            Duration::from_secs(1),
            ctrl_urgent_tx.send(ControlMsg::RemoteLog {
                level: RemoteLogLevel::Error,
                source: "waypipe-server".to_string(),
                message: fallback_msg,
            }),
        )
        .await;
    }

    for flag in &audio_stop_flags {
        flag.store(true, Ordering::Relaxed);
    }
    audio_tasks.abort_all();
    if let Some(va) = opus_virtual.take() {
        let _ = tokio::task::spawn_blocking(move || drop(va)).await;
    }

    // Wait briefly for active UDS/QUIC bridges to flush EOF/Close frames before announcing exit.
    let drain_deadline = tokio::time::sleep(Duration::from_millis(1000));
    tokio::pin!(drain_deadline);
    while !bridge_tasks.is_empty() {
        tokio::select! {
            _ = bridge_tasks.join_next() => {}
            _ = &mut drain_deadline => {
                bridge_tasks.abort_all();
                break;
            }
        }
    }

    let _ = tokio::time::timeout(
        Duration::from_secs(2),
        ctrl_urgent_tx.send(ControlMsg::SessionExit { code: exit_code }),
    )
    .await;
    drop(ctrl_urgent_tx);
    if let Ok(Ok(mut ctrl_send)) = tokio::time::timeout(Duration::from_secs(2), ctrl_writer_task).await
    {
        let _ = ctrl_send.finish();
    }
    let _ = tokio::time::timeout(Duration::from_secs(3), conn.closed()).await;

    Ok(())
}

async fn accept_pulse_proxy(proxy: Option<&ServerPulseProxy>) -> std::io::Result<UnixStream> {
    match proxy {
        Some(p) => p.listener.accept().await.map(|(s, _)| s),
        None => std::future::pending().await,
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_server_channel(
    conn: Connection,
    uds: UnixStream,
    channel_id: u64,
    mode: BridgeMode,
    bulk_threshold_bytes: Arc<AtomicUsize>,
    lane_priorities: watch::Receiver<[i32; 4]>,
    video_expected: bool,
    video_inactive_tx: Option<mpsc::Sender<u64>>,
) -> Result<()> {
    match mode {
        BridgeMode::SingleStream => {
            let (mut send, recv) = conn
                .open_bi()
                .await
                .context("failed opening Phase 1 BiStream")?;
            write_v1_channel_header(&mut send, channel_id).await?;
            bridge_uds_and_quic_v1(uds, send, recv).await
        }
        BridgeMode::MultiStream => {
            let initial_prios = *lane_priorities.borrow();
            let (mut core_send, core_recv) = conn
                .open_bi()
                .await
                .context("failed opening Ordered Core (Lane0Control) BiStream")?;
            let _ = core_send.set_priority(DISPLAY_CORE_PRIORITY);
            write_v2_lane_header(&mut core_send, StreamLane::Lane0Control, channel_id).await?;

            let (mut pipe_send, pipe_recv) = conn
                .open_bi()
                .await
                .context("failed opening Async Pipe (Lane2Bulk) BiStream")?;
            let pipe_prio = if initial_prios[2] <= 0 {
                PIPE_BULK_PRIORITY
            } else {
                initial_prios[2].clamp(5, 30)
            };
            let _ = pipe_send.set_priority(pipe_prio);
            write_v2_lane_header(&mut pipe_send, StreamLane::Lane2Bulk, channel_id).await?;

            let _ = bridge_uds_and_quic_v2_with_options(
                uds,
                (core_send, core_recv),
                (pipe_send, pipe_recv),
                true,
                channel_id,
                bulk_threshold_bytes,
                Some(lane_priorities),
                BridgeV2Options {
                    video_expected,
                    video_inactive_tx,
                },
            )
            .await?;
            Ok(())
        }
    }
}

fn resolve_effective_video(init: &SessionInit, server_no_gpu: bool) -> Option<&str> {
    if server_no_gpu && !init.video_explicit {
        None
    } else {
        init.video.as_deref()
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_waypipe_server(
    waypipe_bin: &Path,
    server_sock_path: &Path,
    wayland_display: &str,
    init: &SessionInit,
    command: &[String],
    server_no_gpu: bool,
    effective_video: Option<&str>,
    audio_envs: &[(String, String)],
) -> Result<Child> {
    let mut cmd = Command::new(waypipe_bin);
    cmd.arg("-s")
        .arg(server_sock_path)
        .arg("--display")
        .arg(wayland_display)
        .arg("-c")
        .arg(&init.compress);
    if server_no_gpu {
        cmd.arg("--no-gpu");
    }
    if let Some(video) = effective_video {
        cmd.arg("--video").arg(video);
    }
    if let Some(threads) = init.threads {
        cmd.arg("--threads").arg(threads.to_string());
    }
    if init.xwayland {
        cmd.arg("--xwls");
    }
    if init.waypipe_debug {
        cmd.arg("-d");
    }
    cmd.env_remove("DISPLAY");
    cmd.env_remove("WAYLAND_DISPLAY");
    if std::env::var_os("XDG_RUNTIME_DIR").is_none() {
        let runtime_dir = server_sock_path.parent().unwrap_or_else(|| Path::new("/tmp"));
        cmd.env("XDG_RUNTIME_DIR", runtime_dir);
    }
    for (k, v) in audio_envs {
        cmd.env(k, v);
    }
    cmd.arg("server")
        .arg("--")
        .args(command)
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);

    #[cfg(unix)]
    unsafe {
        cmd.pre_exec(|| {
            if libc::setpgid(0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }

    cmd.spawn().map_err(|err| {
        if err.kind() == ErrorKind::NotFound {
            anyhow::anyhow!(
                "failed to spawn waypipe server ('{}' not found on remote host; install waypipe or pass --waypipe-bin)",
                waypipe_bin.display()
            )
        } else {
            anyhow::Error::new(err).context(format!(
                "failed to spawn waypipe server ({})",
                waypipe_bin.display()
            ))
        }
    })
}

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

fn find_in_path_env(bin_name: &str, path_env: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    let path_var = path_env?;
    for dir in std::env::split_paths(path_var) {
        let candidate = dir.join(bin_name);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

#[cfg(test)]
fn resolve_remote_command_with_exe(
    command: &[String],
    path_env: Option<&std::ffi::OsStr>,
    current_exe: Option<&Path>,
) -> Result<Vec<String>> {
    resolve_remote_command_with_options(command, path_env, current_exe, false)
}

fn resolve_remote_command_with_options(
    command: &[String],
    path_env: Option<&std::ffi::OsStr>,
    current_exe: Option<&Path>,
    validate_normal_command: bool,
) -> Result<Vec<String>> {
    let Some(first) = command.first().map(String::as_str) else {
        bail!("remote command must not be empty");
    };
    if first == "quic-waypipe-bench" {
        if find_in_path_env("quic-waypipe-bench", path_env).is_some() {
            return Ok(command.to_vec());
        }
        if let Some(parent) = current_exe.and_then(Path::parent) {
            let sibling = parent.join("quic-waypipe-bench");
            if is_executable_file(&sibling) {
                let mut out = command.to_vec();
                out[0] = sibling.to_string_lossy().into_owned();
                return Ok(out);
            }
        }
        bail!("quic-waypipe-bench binary not found on remote host (not in PATH or next to quic-waypipe-server)");
    }

    if validate_normal_command {
        let trimmed = first.trim();
        if trimmed.is_empty() {
            bail!("remote command must not be empty");
        }
        if trimmed.contains('/') {
            let p = Path::new(trimmed);
            if !p.exists() {
                bail!("remote command '{trimmed}' not found on server");
            }
            if !is_executable_file(p) {
                bail!("remote command '{trimmed}' is not executable on server");
            }
        } else if find_in_path_env(trimmed, path_env).is_none() {
            bail!("remote command '{trimmed}' not found in PATH on server");
        }
    }

    Ok(command.to_vec())
}

fn resolve_remote_command(command: &[String], waypipe_bin: &Path) -> Result<Vec<String>> {
    let path_var = std::env::var_os("PATH");
    let exe = std::env::current_exe().ok();
    let validate_normal = waypipe_bin
        .file_name()
        .and_then(|n| n.to_str())
        == Some("waypipe");
    resolve_remote_command_with_options(command, path_var.as_deref(), exe.as_deref(), validate_normal)
}

/// Check whether `xwayland-satellite` is available on this host for `waypipe --xwls`.
pub fn has_xwayland_satellite() -> bool {
    if let Ok(override_bin) = std::env::var("QWP_XWAYLAND_SATELLITE_BIN") {
        let trimmed = override_bin.trim();
        if trimmed.is_empty() {
            return false;
        }
        let path = Path::new(trimmed);
        return if path.components().count() > 1 {
            is_executable_file(path)
        } else {
            find_in_path(trimmed).is_some()
        };
    }
    find_in_path("xwayland-satellite").is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn test_resolve_and_validate_wayland_display_guards_traversal() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::temp_dir().join(format!("qwp-srv-disp-{}-{nanos}", std::process::id()));
        let sess_dir = base.join("s-1");
        std::fs::create_dir_all(&sess_dir).unwrap();

        // Reject traversal, relative paths with '/', leading '-', and control characters
        assert!(resolve_and_validate_wayland_display(Some("../evil"), "1", &base, &sess_dir).is_err());
        assert!(resolve_and_validate_wayland_display(Some("sub/wl-0"), "1", &base, &sess_dir).is_err());
        assert!(resolve_and_validate_wayland_display(Some("/etc/wayland-0"), "1", &base, &sess_dir).is_err());
        assert!(resolve_and_validate_wayland_display(Some("-bad"), "1", &base, &sess_dir).is_err());
        assert!(resolve_and_validate_wayland_display(Some("wl\n0"), "1", &base, &sess_dir).is_err());

        // Accept valid plain display name
        let (arg, sock, lock) =
            resolve_and_validate_wayland_display(Some("wayland-5"), "1", &base, &sess_dir).unwrap();
        assert_eq!(arg, "wayland-5");
        assert!(sock.ends_with("wayland-5"));
        assert!(lock.ends_with("wayland-5.lock"));

        // Accept absolute path inside opts.socket_dir
        let in_sock_dir = base.join("remote-wl-0");
        let in_sock_str = in_sock_dir.to_string_lossy().into_owned();
        let (arg_abs, sock_abs, lock_abs) =
            resolve_and_validate_wayland_display(Some(&in_sock_str), "1", &base, &sess_dir)
                .unwrap();
        assert_eq!(arg_abs, in_sock_str);
        assert_eq!(sock_abs, in_sock_dir);
        assert_eq!(lock_abs, base.join("remote-wl-0.lock"));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn test_resolve_remote_command_bench_fallback() {
        let normal = vec!["xterm".to_string(), "-fa".to_string()];
        assert_eq!(
            resolve_remote_command_with_exe(&normal, None, None).unwrap(),
            normal
        );

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::temp_dir().join(format!("qwp-bench-res-{}-{nanos}", std::process::id()));
        let sibling_dir = base.join("bin");
        std::fs::create_dir_all(&sibling_dir).unwrap();
        let server_exe = sibling_dir.join("quic-waypipe-server");
        let bench_exe = sibling_dir.join("quic-waypipe-bench");
        std::fs::write(&server_exe, b"").unwrap();
        std::fs::write(&bench_exe, b"#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bench_exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let bench_cmd = vec!["quic-waypipe-bench".to_string(), "--fps".to_string(), "60".to_string()];
        let resolved =
            resolve_remote_command_with_exe(&bench_cmd, None, Some(&server_exe)).unwrap();
        assert_eq!(resolved[0], bench_exe.to_string_lossy());
        assert_eq!(&resolved[1..], &["--fps", "60"]);

        let missing_dir = base.join("empty");
        std::fs::create_dir_all(&missing_dir).unwrap();
        let missing_server = missing_dir.join("quic-waypipe-server");
        let err = resolve_remote_command_with_exe(&bench_cmd, None, Some(&missing_server))
            .unwrap_err();
        assert!(err.to_string().contains("quic-waypipe-bench binary not found"));

        let missing_cmd = vec!["nonexistent-qwp-cmd".to_string()];
        let err_missing = resolve_remote_command_with_options(
            &missing_cmd,
            Some(sibling_dir.as_os_str()),
            None,
            true,
        )
        .unwrap_err();
        assert!(err_missing.to_string().contains("not found in PATH on server"));

        let non_exec = base.join("not-exec.sh");
        std::fs::write(&non_exec, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&non_exec, std::fs::Permissions::from_mode(0o644)).unwrap();
            let err_perm = resolve_remote_command_with_options(
                &[non_exec.to_string_lossy().into_owned()],
                None,
                None,
                true,
            )
            .unwrap_err();
            assert!(err_perm.to_string().contains("is not executable on server"));
        }

        let _ = std::fs::remove_dir_all(&base);
    }
}
