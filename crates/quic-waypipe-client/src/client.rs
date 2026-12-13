use std::collections::{HashMap, HashSet};
use std::io::ErrorKind;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use quinn::{Connection, RecvStream, SendStream};
use tokio::net::UnixStream;
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, watch, Mutex};
use tokio::task::JoinSet;
use tracing::{debug, error, info, warn};

use quic_waypipe_core::config::{default_config_dir, find_client_device, RemoteDevice};
use quic_waypipe_core::constants::CONTROL_STREAM_PRIORITY;
use quic_waypipe_core::control::{
    read_control_msg, write_control_msg, AudioMode, BridgeMode, ControlMsg, ControlMsgReader,
    RemoteLogLevel, SessionInit, VideoErrorKind, VideoErrorSide,
};
use quic_waypipe_core::diagnostics::{record_video_error, record_video_inactive};
use quic_waypipe_core::error_log::{append_error_log, ErrorLogLevel};
use quic_waypipe_core::profile::{
    CongestionAlgorithm, NetworkProfile, ProfileOverrides, ProfilePreset, TransportProfileSpec,
    WaypipeSettings,
};
use quic_waypipe_core::tls::build_client_config_with_settings;
use quic_waypipe_core::transport::{
    apply_runtime_window_limits, build_client_endpoint, connect_with_timeout,
    quic_connect_timeout, rebind_endpoint, unspecified_bind_addr,
};
use quic_waypipe_relay::audio::{
    bridge_audio_pulse_stream, decode_datagrams_to_pcm_queue, decode_quic_to_pcm_channel,
    discover_local_pulse_socket, encode_pcm_channel_to_quic_with_control,
    encode_pcm_queue_to_datagrams_with_control, read_local_pulse_cookie,
    spawn_pulse_playback_queue_with_err, spawn_pulse_playback_thread_with_err,
    spawn_pulse_record_queue_with_err, spawn_pulse_record_thread_with_err, OpusRuntimeControl,
    MODE_AUDIO_OPUS, MODE_AUDIO_OPUS_DGRAM, MODE_AUDIO_PULSE, OPUS_DGRAM_DIR_MIC,
    OPUS_DGRAM_DIR_SPEAKER,
};
use quic_waypipe_relay::bridge_v1::{bridge_uds_and_quic_v1, MODE_SINGLE_STREAM};
use quic_waypipe_relay::bridge_v2::{
    bridge_uds_and_quic_v2_with_control, QuicBiStream, MODE_MULTI_STREAM,
};
use quic_waypipe_relay::gpu::{
    check_video_hw_support, probe_vulkan_video_capabilities, VulkanVideoCapabilities,
};
use quic_waypipe_relay::runtime::SocketCleanup;
use quic_waypipe_relay::telemetry::log_resolved_profile;
use quic_waypipe_relay::waypipe_stderr::spawn_waypipe_stderr_monitor_with_logs;
use quic_waypipe_relay::wire::StreamLane;

use crate::cli::ClientCli;
use crate::notify::{
    confirm_transport_reconfigure, send_video_error_notification, send_video_inactive_notification,
    send_warn_notification, should_use_japanese, ConfirmReconfigureOutcome,
};

static SESSION_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Context used by `quic-waypipe-client` to persist runtime app diagnostics and send desktop notifications.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientDiagnosticsContext {
    pub config_dir: PathBuf,
    pub device_id: String,
    pub device_name: String,
    pub app_id: Option<String>,
    pub app_name: String,
    pub notify_bin_override: Option<PathBuf>,
    pub disable_desktop_notify: bool,
}

#[derive(Debug, Clone)]
pub struct ClientOpts {
    pub connect: SocketAddr,
    pub server_name: String,
    pub cert: PathBuf,
    pub key: PathBuf,
    pub server_ca: PathBuf,
    pub waypipe_bin: PathBuf,
    pub socket_dir: PathBuf,
    pub profile: Option<ProfilePreset>,
    pub compress: Option<String>,
    pub no_gpu: bool,
    pub video: Option<String>,
    pub threads: Option<u32>,
    pub display: Option<String>,
    pub single_stream: bool,
    pub bulk_threshold_kb: Option<usize>,
    pub audio: AudioMode,
    pub audio_mic: bool,
    pub audio_bitrate_kbps: Option<u32>,
    pub xwayland: bool,
    pub congestion: Option<CongestionAlgorithm>,
    pub waypipe_debug: bool,
    pub command: Vec<String>,
    pub local_wayland_display: Option<String>,
    pub local_pulse_server: Option<PathBuf>,
    pub local_pulse_cookie: Option<Vec<u8>>,
    pub diagnostics_ctx: Option<ClientDiagnosticsContext>,
    pub force_reconfigure: bool,
    pub confirm_dialog_bin_override: Option<PathBuf>,
}

fn command_basename(cmd: Option<&String>) -> Option<&str> {
    let raw = cmd?.trim();
    if raw.is_empty() {
        return None;
    }
    Path::new(raw)
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .or(Some(raw))
}

fn resolve_app_diagnostics_identity(
    dev: &RemoteDevice,
    explicit_app_id: Option<&str>,
    command: &[String],
) -> (Option<String>, String) {
    let fallback_name = command_basename(command.first())
        .unwrap_or("remote-app")
        .to_string();

    if let Some(id) = explicit_app_id.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(name) = dev
            .installed_apps
            .get(id)
            .map(|a| a.app_name.clone())
            .or_else(|| {
                dev.cached_remote_apps
                    .iter()
                    .find(|a| a.id == id)
                    .map(|a| a.name.clone())
            })
        {
            return (Some(id.to_string()), name);
        }
        return (None, fallback_name);
    }

    let exact_matches: Vec<_> = dev
        .cached_remote_apps
        .iter()
        .filter(|a| a.command_args == command)
        .collect();
    let matched = if let Some(installed) = exact_matches
        .iter()
        .find(|a| dev.installed_apps.contains_key(&a.id))
    {
        Some(*installed)
    } else if exact_matches.len() == 1 {
        Some(exact_matches[0])
    } else {
        let target_bin = command_basename(command.first());
        let bin_matches: Vec<_> = dev
            .cached_remote_apps
            .iter()
            .filter(|a| target_bin.is_some() && command_basename(a.command_args.first()) == target_bin)
            .collect();
        let installed_bin: Vec<_> = bin_matches
            .iter()
            .copied()
            .filter(|a| dev.installed_apps.contains_key(&a.id))
            .collect();
        if installed_bin.len() == 1 {
            Some(installed_bin[0])
        } else if bin_matches.len() == 1 {
            Some(bin_matches[0])
        } else {
            None
        }
    };

    match matched {
        Some(app) => (Some(app.id.clone()), app.name.clone()),
        None => (None, fallback_name),
    }
}

/// Resolve CLI `quic-waypipe-client` arguments into concrete `ClientOpts` by merging
/// `RemoteDevice` metadata, local mTLS certificates, `DeviceQuicOptions`, and explicit CLI overrides.
pub fn resolve_client_opts(args: ClientCli) -> Result<ClientOpts> {
    let cfg_dir = args.config_dir.unwrap_or_else(default_config_dir);
    let dev = find_client_device(&cfg_dir, &args.device)?;
    let connect = match args.connect {
        Some(addr) => addr,
        None => dev.connect_addr()?,
    };
    let cert = dev.client_cert_path();
    let key = dev.client_key_path();
    let server_ca = dev.server_ca_path();
    for (label, path) in [
        ("client certificate", &cert),
        ("client private key", &key),
        ("pinned server certificate", &server_ca),
    ] {
        if !path.is_file() {
            bail!(
                "missing {label} for device '{}' at {} (reissue certificates from GUI)",
                dev.id,
                path.display()
            );
        }
    }

    let non_empty_trimmed = |opt: Option<&str>| -> Option<String> {
        opt.map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
    };

    let profile = args.profile.or(dev.quic_options.profile);
    let compress =
        non_empty_trimmed(args.compress.as_deref()).or_else(|| non_empty_trimmed(dev.quic_options.compress.as_deref()));
    let video =
        non_empty_trimmed(args.video.as_deref()).or_else(|| non_empty_trimmed(dev.quic_options.video.as_deref()));
    let no_gpu = if args.gpu {
        false
    } else if args.no_gpu {
        true
    } else {
        dev.quic_options.no_gpu
    };
    let threads = args.threads.or(dev.quic_options.threads);
    let single_stream = if args.multi_stream {
        false
    } else if args.single_stream {
        true
    } else {
        dev.quic_options.single_stream
    };
    let xwayland = if args.no_xwayland {
        false
    } else if args.xwayland {
        true
    } else {
        dev.quic_options.xwayland
    };
    let bulk_threshold_kb = args.bulk_threshold_kb.or(dev.quic_options.bulk_threshold_kb);
    let audio = args.audio.unwrap_or(dev.quic_options.audio);
    let audio_mic = if args.no_audio_mic {
        false
    } else if args.audio_mic {
        true
    } else {
        dev.quic_options.audio_mic
    };
    let audio_bitrate_kbps = args
        .audio_bitrate_kbps
        .or(dev.quic_options.audio_bitrate_kbps);

    let (app_id, app_name) =
        resolve_app_diagnostics_identity(&dev, args.app_id.as_deref(), &args.command);
    let diagnostics_ctx = Some(ClientDiagnosticsContext {
        config_dir: cfg_dir,
        device_id: dev.id,
        device_name: dev.name,
        app_id,
        app_name,
        notify_bin_override: None,
        disable_desktop_notify: false,
    });

    Ok(ClientOpts {
        connect,
        server_name: dev.server_name,
        cert,
        key,
        server_ca,
        waypipe_bin: args.waypipe_bin,
        socket_dir: args.socket_dir,
        profile,
        compress,
        no_gpu,
        video,
        threads,
        display: args.display,
        single_stream,
        bulk_threshold_kb,
        audio,
        audio_mic,
        audio_bitrate_kbps,
        xwayland,
        congestion: args.congestion,
        waypipe_debug: args.waypipe_debug,
        command: args.command,
        local_wayland_display: None,
        local_pulse_server: None,
        local_pulse_cookie: None,
        diagnostics_ctx,
        force_reconfigure: args.force_reconfigure,
        confirm_dialog_bin_override: None,
    })
}

struct PendingChannel {
    core: Option<QuicBiStream>,
    pipe: Option<QuicBiStream>,
    created_at: Instant,
}

impl Default for PendingChannel {
    fn default() -> Self {
        Self {
            core: None,
            pipe: None,
            created_at: Instant::now(),
        }
    }
}

impl PendingChannel {
    fn insert(&mut self, lane: StreamLane, stream: QuicBiStream) -> Result<()> {
        let slot = match lane {
            StreamLane::Lane0Control => &mut self.core,
            StreamLane::Lane2Bulk => &mut self.pipe,
            _ => bail!("unexpected Phase 2 lane {lane:?} for Option A bridge"),
        };
        if slot.is_some() {
            bail!("duplicate stream registration for lane {lane:?}");
        }
        *slot = Some(stream);
        Ok(())
    }

    fn take_complete(&mut self) -> Option<(QuicBiStream, QuicBiStream)> {
        if self.core.is_some() && self.pipe.is_some() {
            Some((self.core.take().unwrap(), self.pipe.take().unwrap()))
        } else {
            None
        }
    }
}

#[derive(Clone)]
struct ClientAudioDispatchCtx {
    pulse_sock: Option<PathBuf>,
    mic_enabled: bool,
    initial_ctrl: OpusRuntimeControl,
    prio_rx: watch::Receiver<i32>,
    tasks: Arc<Mutex<JoinSet<()>>>,
    stop_flags: Arc<StdMutex<Vec<Arc<AtomicBool>>>>,
    audio_err_tx: mpsc::Sender<String>,
}

fn client_error_log_dir(opts: &ClientOpts) -> PathBuf {
    if let Some(ref ctx) = opts.diagnostics_ctx {
        return ctx.config_dir.clone();
    }
    if let Some(parent) = opts.cert.parent() {
        return parent.to_path_buf();
    }
    opts.socket_dir.clone()
}

fn emit_structured_client_log(level: RemoteLogLevel, source: &str, message: &str) {
    let tag = match level {
        RemoteLogLevel::Error => "ERROR",
        RemoteLogLevel::Warn => "WARN",
    };
    let clean: String = message.split_whitespace().collect::<Vec<_>>().join(" ");
    if !clean.is_empty() {
        eprintln!("[QWP_LOG:{tag}][{source}] {clean}");
    }
}

#[allow(clippy::too_many_arguments)]
fn report_client_event(
    log_dir: &Path,
    diagnostics_ctx: Option<&ClientDiagnosticsContext>,
    level: RemoteLogLevel,
    source: &str,
    title: &str,
    message: &str,
    send_warn_os_notify: bool,
) {
    emit_structured_client_log(level, source, message);
    let err_lvl = match level {
        RemoteLogLevel::Warn => ErrorLogLevel::Warn,
        RemoteLogLevel::Error => ErrorLogLevel::Error,
    };
    let dev_id = diagnostics_ctx.map(|c| c.device_id.as_str());
    let app_id = diagnostics_ctx.and_then(|c| c.app_id.as_deref());
    if let Err(err) = append_error_log(
        log_dir,
        err_lvl,
        "client",
        source,
        title,
        message,
        dev_id,
        app_id,
    ) {
        eprintln!("[WARN][client/error_log] failed writing error-logs.json: {err:#}");
    }
    if level == RemoteLogLevel::Warn && send_warn_os_notify {
        let japanese = should_use_japanese(log_dir);
        let app_label = diagnostics_ctx
            .map(|c| c.app_name.as_str())
            .unwrap_or("quic-waypipe");
        let notify_title = if japanese {
            format!("quic-waypipe 警告 ({app_label})")
        } else {
            format!("quic-waypipe warning ({app_label})")
        };
        let bin_ov = diagnostics_ctx.and_then(|c| c.notify_bin_override.clone());
        let disable_notify = diagnostics_ctx.is_some_and(|c| c.disable_desktop_notify);
        let msg_owned = message.to_string();
        let _ = std::thread::Builder::new()
            .name("qwp-warn-notify".to_string())
            .spawn(move || {
                send_warn_notification(
                    &notify_title,
                    &msg_owned,
                    bin_ov.as_deref(),
                    disable_notify,
                );
            });
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_video_error_diag_task(
    log_dir: &Path,
    side: VideoErrorSide,
    kind: VideoErrorKind,
    detail: String,
    video_spec: Option<String>,
    diagnostics_ctx: Option<&ClientDiagnosticsContext>,
    seen_video_errors: &mut HashSet<(VideoErrorSide, VideoErrorKind)>,
    diag_tasks: &mut JoinSet<()>,
) {
    if !seen_video_errors.insert((side, kind)) {
        return;
    }
    warn!(?side, ?kind, %detail, "waypipe video error detected");
    let side_str = match side {
        VideoErrorSide::Server => "server",
        VideoErrorSide::Client => "client",
    };
    let msg = format!("video error ({kind:?}): {detail}");
    report_client_event(
        log_dir,
        diagnostics_ctx,
        RemoteLogLevel::Error,
        side_str,
        &format!("video error ({kind:?})"),
        &msg,
        false,
    );
    let Some(ctx) = diagnostics_ctx.cloned() else {
        return;
    };
    diag_tasks.spawn_blocking(move || {
        let should_notify = if let Some(ref app_id) = ctx.app_id {
            match record_video_error(
                &ctx.config_dir,
                &ctx.device_id,
                app_id,
                side,
                kind,
                detail.clone(),
                video_spec,
            ) {
                Ok(notify) => notify,
                Err(err) => {
                    debug!(error = %err, "failed persisting video error diagnostics");
                    true
                }
            }
        } else {
            true
        };
        if should_notify {
            send_video_error_notification(
                &ctx.config_dir,
                &ctx.app_name,
                side,
                kind,
                &detail,
                ctx.notify_bin_override.as_deref(),
                ctx.disable_desktop_notify,
            );
        }
    });
}

async fn flush_diag_tasks(diag_tasks: &mut JoinSet<()>) {
    let deadline = tokio::time::sleep(Duration::from_secs(4));
    tokio::pin!(deadline);
    while !diag_tasks.is_empty() {
        tokio::select! {
            _ = diag_tasks.join_next() => {}
            _ = &mut deadline => {
                diag_tasks.abort_all();
                break;
            }
        }
    }
}

async fn stop_waypipe_child(child: &mut Child) {
    let _ = child.kill().await;
    let _ = child.wait().await;
}

/// Run the QUIC relay client and return the remote command's exit code.
pub async fn run_client(opts: ClientOpts) -> Result<i32> {
    let overrides = ProfileOverrides {
        congestion: opts.congestion,
        compress: opts.compress.clone(),
        video: opts.video.clone(),
        no_gpu: opts.no_gpu,
        threads: opts.threads,
        single_stream: opts.single_stream,
        bulk_threshold_kb: opts.bulk_threshold_kb,
        audio: opts.audio,
        audio_mic: opts.audio_mic,
        audio_bitrate_kbps: opts.audio_bitrate_kbps,
    };

    let startup_spec = TransportProfileSpec::from_startup_opts(opts.profile, opts.congestion);
    let initial_quic_settings = startup_spec.to_quic_settings();
    let client_cfg = build_client_config_with_settings(
        &opts.cert,
        &opts.key,
        &opts.server_ca,
        &initial_quic_settings,
    )?;

    let error_log_dir = client_error_log_dir(&opts);
    let (local_pulse_sock, pulse_cookie) = if opts.audio == AudioMode::Pulse {
        let sock = discover_local_pulse_socket(opts.local_pulse_server.as_deref())?;
        if !sock.exists() {
            let msg = format!(
                "local PulseAudio/PipeWire socket {} was not found; PulseAudio forwarding may fail (ensure audio daemon is running or use opus/none)",
                sock.display()
            );
            warn!(path = %sock.display(), "{msg}");
            report_client_event(
                &error_log_dir,
                opts.diagnostics_ctx.as_ref(),
                RemoteLogLevel::Warn,
                "audio",
                "PulseAudio socket unavailable",
                &msg,
                true,
            );
        }
        let cookie = read_local_pulse_cookie(opts.local_pulse_cookie.as_deref());
        (Some(sock), cookie)
    } else {
        (None, None)
    };

    let seq = SESSION_COUNTER.fetch_add(1, Ordering::Relaxed);
    std::fs::create_dir_all(&opts.socket_dir).with_context(|| {
        format!(
            "failed to create socket directory {}",
            opts.socket_dir.display()
        )
    })?;

    let client_sock_path = opts
        .socket_dir
        .join(format!("qwp-c-{}-{seq}.sock", std::process::id()));
    let _ = std::fs::remove_file(&client_sock_path);
    let _sock_guard = SocketCleanup(client_sock_path.clone());

    let bind_addr = unspecified_bind_addr(opts.connect.is_ipv6());
    let endpoint = build_client_endpoint(bind_addr, client_cfg)?;

    let mut conn = connect_with_timeout(
        &endpoint,
        opts.connect,
        &opts.server_name,
        quic_connect_timeout(startup_spec.profile),
        "QUIC mTLS connection to server failed",
    )
    .await?;
    info!(remote = %opts.connect, "connected to quic-waypipe-server");

    let (mut ctrl_send, mut ctrl_recv) = conn
        .open_bi()
        .await
        .context("failed opening control stream")?;
    let _ = ctrl_send.set_priority(CONTROL_STREAM_PRIORITY);

    const MAX_TRANSPORT_NEGOTIATION_ATTEMPTS: usize = 3;
    let mut force_reset = opts.force_reconfigure;
    let mut reconnects = 0usize;
    loop {
        if let Err(err) = write_control_msg(
            &mut ctrl_send,
            &ControlMsg::ConfigureServerTransport {
                profile: startup_spec.profile,
                congestion: startup_spec.congestion,
                force_reset_sessions: force_reset,
            },
        )
        .await
        {
            if reconnects < MAX_TRANSPORT_NEGOTIATION_ATTEMPTS {
                reconnects += 1;
                drop(ctrl_send);
                drop(ctrl_recv);
                conn.close(0u32.into(), b"reconnecting transport negotiation");
                conn = connect_with_timeout(
                    &endpoint,
                    opts.connect,
                    &opts.server_name,
                    quic_connect_timeout(startup_spec.profile),
                    "QUIC mTLS reconnect to server failed",
                )
                .await?;
                let (new_send, new_recv) = conn
                    .open_bi()
                    .await
                    .context("failed opening control stream after reconnect")?;
                ctrl_send = new_send;
                ctrl_recv = new_recv;
                let _ = ctrl_send.set_priority(CONTROL_STREAM_PRIORITY);
                continue;
            }
            return Err(err);
        }

        match read_control_msg(&mut ctrl_recv).await? {
            Some(ControlMsg::ConfigureServerTransportAck {
                reconnect_required,
                applied_profile,
                applied_congestion,
                reset_sessions_count,
                confirmation_required,
                active_sessions_count,
                active_session_labels,
            }) => {
                if confirmation_required {
                    let cfg_dir = opts
                        .diagnostics_ctx
                        .as_ref()
                        .map(|ctx| ctx.config_dir.clone())
                        .unwrap_or_else(default_config_dir);
                    let app_label = opts
                        .diagnostics_ctx
                        .as_ref()
                        .map(|ctx| ctx.app_name.clone())
                        .or_else(|| command_basename(opts.command.first()).map(str::to_string))
                        .unwrap_or_else(|| "app".to_string());
                    let dialog_bin = opts.confirm_dialog_bin_override.clone();
                    let desired_profile = startup_spec.profile;
                    let desired_congestion = startup_spec.congestion;

                    let outcome = tokio::task::spawn_blocking(move || {
                        confirm_transport_reconfigure(
                            &cfg_dir,
                            &app_label,
                            applied_profile,
                            applied_congestion,
                            desired_profile,
                            desired_congestion,
                            active_sessions_count,
                            &active_session_labels,
                            dialog_bin.as_deref(),
                        )
                    })
                    .await
                    .unwrap_or(ConfirmReconfigureOutcome::Unavailable);

                    match outcome {
                        ConfirmReconfigureOutcome::Confirmed => {
                            force_reset = true;
                            continue;
                        }
                        ConfirmReconfigureOutcome::Declined => {
                            info!(
                                active_sessions_count,
                                "user declined stopping active sessions; cancelling launch"
                            );
                            drop(ctrl_send);
                            drop(ctrl_recv);
                            conn.close(0u32.into(), b"user cancelled transport reconfigure");
                            return Ok(0);
                        }
                        ConfirmReconfigureOutcome::Unavailable => {
                            let msg = format!(
                                "cannot confirm stopping {active_sessions_count} active server session(s): no confirmation dialog tool (zenity/kdialog) or interactive TTY available (use --force-reconfigure to override)"
                            );
                            report_client_event(
                                &error_log_dir,
                                opts.diagnostics_ctx.as_ref(),
                                RemoteLogLevel::Error,
                                "client",
                                "confirmation dialog unavailable",
                                &msg,
                                false,
                            );
                            drop(ctrl_send);
                            drop(ctrl_recv);
                            conn.close(1u32.into(), b"confirmation unavailable");
                            bail!("{msg}");
                        }
                    }
                }

                if reconnect_required {
                    reconnects += 1;
                    if reconnects > MAX_TRANSPORT_NEGOTIATION_ATTEMPTS {
                        conn.close(1u32.into(), b"transport negotiation exceeded attempts");
                        bail!("server transport profile kept changing during reconnect");
                    }
                    info!(
                        profile = ?applied_profile,
                        congestion = ?applied_congestion,
                        reset_sessions_count,
                        "server reconfigured QUIC transport profile; reconnecting"
                    );
                    drop(ctrl_send);
                    drop(ctrl_recv);
                    conn.close(0u32.into(), b"reconnecting with updated transport profile");
                    conn = connect_with_timeout(
                        &endpoint,
                        opts.connect,
                        &opts.server_name,
                        quic_connect_timeout(applied_profile),
                        "QUIC mTLS reconnect to server failed",
                    )
                    .await?;
                    let (new_send, new_recv) = conn
                        .open_bi()
                        .await
                        .context("failed opening control stream after reconnect")?;
                    ctrl_send = new_send;
                    ctrl_recv = new_recv;
                    let _ = ctrl_send.set_priority(CONTROL_STREAM_PRIORITY);
                    continue;
                }

                break;
            }
            Some(ControlMsg::Error { message }) => {
                report_client_event(
                    &error_log_dir,
                    opts.diagnostics_ctx.as_ref(),
                    RemoteLogLevel::Error,
                    "server",
                    "server rejected transport configuration",
                    &message,
                    false,
                );
                conn.close(1u32.into(), b"error");
                bail!("server rejected transport configuration: {message}");
            }
            other => {
                let msg = format!("unexpected response to ConfigureServerTransport: {other:?}");
                report_client_event(
                    &error_log_dir,
                    opts.diagnostics_ctx.as_ref(),
                    RemoteLogLevel::Error,
                    "client",
                    "unexpected transport response",
                    &msg,
                    false,
                );
                conn.close(1u32.into(), b"unexpected control msg");
                bail!("{msg}");
            }
        }
    }

    let explicit_video = overrides.video.is_some();
    let mut profile = NetworkProfile::resolve(opts.profile, &overrides);

    let (gpu_caps, effective_no_gpu) = if profile.waypipe.no_gpu {
        (VulkanVideoCapabilities::default(), true)
    } else {
        let caps = tokio::task::spawn_blocking(probe_vulkan_video_capabilities)
            .await
            .unwrap_or_default();
        if !caps.has_dmabuf_gpu {
            info!("local host lacks usable Vulkan/DRM DMABUF device; auto-enabling --no-gpu");
            report_client_event(
                &error_log_dir,
                opts.diagnostics_ctx.as_ref(),
                RemoteLogLevel::Warn,
                "client",
                "GPU unavailable; auto-enabled --no-gpu",
                "local host lacks usable Vulkan/DRM DMABUF device; auto-enabled --no-gpu",
                true,
            );
            (caps, true)
        } else {
            (caps, false)
        }
    };
    if profile.waypipe.no_gpu
        && explicit_video
        && overrides
            .video
            .as_deref()
            .is_some_and(|v| !v.trim().eq_ignore_ascii_case("none"))
    {
        let video_val = overrides.video.as_deref().unwrap_or("");
        let msg = format!(
            "--no-gpu is enabled while --video '{video_val}' is set; DMABUF video encoding cannot activate"
        );
        report_client_event(
            &error_log_dir,
            opts.diagnostics_ctx.as_ref(),
            RemoteLogLevel::Warn,
            "video-config",
            "--no-gpu conflicts with --video",
            &msg,
            false,
        );
    }
    if effective_no_gpu && !explicit_video {
        profile.waypipe.video = None;
    }
    let client_precheck_hw_err = if !effective_no_gpu {
        profile
            .waypipe
            .video
            .as_deref()
            .and_then(|v| check_video_hw_support(v, VideoErrorSide::Client, gpu_caps))
    } else {
        None
    };
    log_resolved_profile(&profile);

    let initial_runtime = profile.to_runtime_params();
    apply_runtime_window_limits(
        &conn,
        initial_runtime.send_window_bytes,
        initial_runtime.receive_window_bytes,
    );

    let mut diag_tasks: JoinSet<()> = JoinSet::new();
    let mut seen_video_errors: HashSet<(VideoErrorSide, VideoErrorKind)> = HashSet::new();
    let mut emitted_error_count: usize = 0;
    if let Some(detail) = client_precheck_hw_err {
        emitted_error_count += 1;
        spawn_video_error_diag_task(
            &error_log_dir,
            VideoErrorSide::Client,
            VideoErrorKind::HwUnsupported,
            detail,
            profile.waypipe.video.clone(),
            opts.diagnostics_ctx.as_ref(),
            &mut seen_video_errors,
            &mut diag_tasks,
        );
    }

    let mut waypipe_child = match spawn_waypipe_client(
        &opts.waypipe_bin,
        &client_sock_path,
        &profile.waypipe,
        effective_no_gpu,
        opts.waypipe_debug,
        opts.local_wayland_display.as_deref(),
    ) {
        Ok(child) => child,
        Err(err) => {
            conn.close(1u32.into(), b"waypipe client spawn error");
            flush_diag_tasks(&mut diag_tasks).await;
            return Err(err);
        }
    };
    let (client_video_err_tx, mut client_video_err_rx) =
        mpsc::channel::<(VideoErrorKind, String)>(16);
    let (client_log_tx, mut client_log_rx) =
        mpsc::channel::<(RemoteLogLevel, String, String)>(32);
    let client_stderr_task = waypipe_child.stderr.take().map(|stderr| {
        spawn_waypipe_stderr_monitor_with_logs(stderr, client_video_err_tx, Some(client_log_tx))
    });

    if let Err(err) = wait_for_waypipe_client_socket(&mut waypipe_child, &client_sock_path).await {
        conn.close(1u32.into(), b"waypipe client socket error");
        stop_waypipe_child(&mut waypipe_child).await;
        let tail_lines: Vec<String> = if let Some(handle) = client_stderr_task {
            tokio::time::timeout(Duration::from_millis(500), handle)
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        while let Ok((kind, detail)) = client_video_err_rx.try_recv() {
            spawn_video_error_diag_task(
                &error_log_dir,
                VideoErrorSide::Client,
                kind,
                detail,
                profile.waypipe.video.clone(),
                opts.diagnostics_ctx.as_ref(),
                &mut seen_video_errors,
                &mut diag_tasks,
            );
        }
        while let Ok((level, _source, message)) = client_log_rx.try_recv() {
            report_client_event(
                &error_log_dir,
                opts.diagnostics_ctx.as_ref(),
                level,
                "waypipe-client",
                "waypipe client log",
                &message,
                level == RemoteLogLevel::Warn,
            );
        }
        flush_diag_tasks(&mut diag_tasks).await;
        if tail_lines.is_empty() {
            return Err(err);
        }
        let joined = tail_lines.join(" | ");
        bail!("{err:#}: {joined}");
    }

    let mode = if profile.bridge.single_stream {
        BridgeMode::SingleStream
    } else {
        BridgeMode::MultiStream
    };

    let init_msg = ControlMsg::Init(Box::new(SessionInit {
        command: opts.command.clone(),
        compress: profile.waypipe.compress.clone(),
        no_gpu: effective_no_gpu,
        video: profile.waypipe.video.clone(),
        display: opts.display.clone(),
        mode,
        bulk_threshold_kb: profile.bridge.bulk_threshold_kb,
        audio: profile.audio.mode,
        audio_mic: profile.audio.mic,
        audio_bitrate_kbps: profile.audio.bitrate_kbps,
        pulse_cookie,
        threads: profile.waypipe.threads,
        audio_fec_loss_perc: profile.audio.fec_loss_perc,
        audio_dtx: profile.audio.dtx,
        runtime_params: Some(initial_runtime.clone()),
        xwayland: opts.xwayland,
        waypipe_debug: opts.waypipe_debug,
        video_explicit: explicit_video && profile.waypipe.video.is_some(),
        forward_remote_logs: true,
    }));
    if let Err(err) = write_control_msg(&mut ctrl_send, &init_msg).await {
        conn.close(1u32.into(), b"init write failed");
        stop_waypipe_child(&mut waypipe_child).await;
        if let Some(handle) = client_stderr_task {
            let _ = tokio::time::timeout(Duration::from_millis(500), handle).await;
        }
        flush_diag_tasks(&mut diag_tasks).await;
        return Err(err);
    }

    let ready_res = read_control_msg(&mut ctrl_recv).await;
    match ready_res {
        Ok(Some(ControlMsg::Ready {
            session_id,
            wayland_display,
        })) => {
            info!(
                %session_id,
                %wayland_display,
                ?mode,
                audio = ?profile.audio.mode,
                audio_mic = profile.audio.mic,
                "remote session ready"
            );
        }
        Ok(Some(ControlMsg::Error { message })) => {
            report_client_event(
                &error_log_dir,
                opts.diagnostics_ctx.as_ref(),
                RemoteLogLevel::Error,
                "server",
                "server rejected session",
                &message,
                false,
            );
            conn.close(1u32.into(), b"error");
            stop_waypipe_child(&mut waypipe_child).await;
            if let Some(handle) = client_stderr_task {
                let _ = tokio::time::timeout(Duration::from_millis(500), handle).await;
            }
            while let Ok((level, _source, msg)) = client_log_rx.try_recv() {
                report_client_event(
                    &error_log_dir,
                    opts.diagnostics_ctx.as_ref(),
                    level,
                    "waypipe-client",
                    "waypipe client log",
                    &msg,
                    level == RemoteLogLevel::Warn,
                );
            }
            flush_diag_tasks(&mut diag_tasks).await;
            bail!("server rejected session: {message}");
        }
        Ok(other) => {
            conn.close(1u32.into(), b"unexpected control msg");
            stop_waypipe_child(&mut waypipe_child).await;
            if let Some(handle) = client_stderr_task {
                let _ = tokio::time::timeout(Duration::from_millis(500), handle).await;
            }
            flush_diag_tasks(&mut diag_tasks).await;
            bail!("unexpected initial control response from server: {other:?}");
        }
        Err(err) => {
            conn.close(1u32.into(), b"init read failed");
            stop_waypipe_child(&mut waypipe_child).await;
            if let Some(handle) = client_stderr_task {
                let _ = tokio::time::timeout(Duration::from_millis(500), handle).await;
            }
            flush_diag_tasks(&mut diag_tasks).await;
            return Err(err);
        }
    }

    let pending: Arc<StdMutex<HashMap<u64, PendingChannel>>> =
        Arc::new(StdMutex::new(HashMap::new()));
    let mut bridge_tasks: JoinSet<()> = JoinSet::new();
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

    let (audio_err_tx, mut audio_err_rx) = mpsc::channel::<String>(16);
    let mut seen_audio_errors: HashSet<String> = HashSet::new();
    let audio_ctx = ClientAudioDispatchCtx {
        pulse_sock: local_pulse_sock,
        mic_enabled: profile.audio.mic,
        initial_ctrl: initial_opus_ctrl,
        prio_rx: opus_prio_rx,
        tasks: Arc::new(Mutex::new(JoinSet::new())),
        stop_flags: Arc::new(StdMutex::new(Vec::new())),
        audio_err_tx,
    };

    let (ctrl_ping_tx, mut ctrl_ping_rx) = mpsc::channel::<ControlMsg>(4);
    let ctrl_conn = conn.clone();
    let ctrl_writer_task = tokio::spawn(async move {
        while let Some(msg) = ctrl_ping_rx.recv().await {
            let t0 = Instant::now();
            if let Err(err) = write_control_msg(&mut ctrl_send, &msg).await {
                debug!(error = %err, "client control writer ended");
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
                    "slow client ControlMsg write"
                );
            }
        }
    });

    let mut ctrl_reader = ControlMsgReader::new();
    let mut ping_nonce: u64 = 1000;
    let mut inflight_ping: Option<(u64, Instant)> = None;
    let mut app_overhead_samples: Vec<f64> = Vec::with_capacity(32);
    let mut prev_cli_diag_stats = conn.stats();
    let mut maintenance_interval = tokio::time::interval(Duration::from_secs(2));
    maintenance_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    maintenance_interval.tick().await;
    let mut video_inactive_handled = false;

    #[cfg(unix)]
    let mut sigusr1 = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::user_defined1())
        .context("failed installing SIGUSR1 handler")?;

    let exit_code: i32 = loop {
        #[cfg(unix)]
        let sigusr1_fut = sigusr1.recv();
        #[cfg(not(unix))]
        let sigusr1_fut = std::future::pending::<Option<()>>();

        tokio::select! {
            bi_res = conn.accept_bi() => {
                match bi_res {
                    Ok((send, recv)) => {
                        let sock = client_sock_path.clone();
                        let conn_clone = conn.clone();
                        let pending_clone = Arc::clone(&pending);
                        let bulk_clone = Arc::clone(&shared_bulk_threshold);
                        let prio_rx_clone = lane_prio_rx.clone();
                        let audio_clone = audio_ctx.clone();
                        bridge_tasks.spawn(async move {
                            if let Err(err) = dispatch_client_stream(
                                conn_clone,
                                send,
                                recv,
                                sock,
                                pending_clone,
                                bulk_clone,
                                prio_rx_clone,
                                audio_clone,
                            ).await {
                                warn!(error = %format!("{err:#}"), "client stream dispatch failed");
                            }
                        });
                    }
                    Err(err) => {
                        let msg = format!("QUIC connection closed while accepting data streams: {err}");
                        warn!(error = %err, "QUIC connection closed while accepting data streams");
                        emitted_error_count += 1;
                        report_client_event(
                            &error_log_dir,
                            opts.diagnostics_ctx.as_ref(),
                            RemoteLogLevel::Error,
                            "client",
                            "QUIC connection closed",
                            &msg,
                            false,
                        );
                        break 1;
                    }
                }
            }
            ctrl_res = ctrl_reader.read_next(&mut ctrl_recv) => {
                match ctrl_res {
                    Ok(Some(ControlMsg::Pong(got))) => {
                        if let Some((expected_nonce, sent_at)) = inflight_ping {
                            if got == expected_nonce {
                                inflight_ping = None;
                                let control_rtt_ms = sent_at.elapsed().as_secs_f64() * 1000.0;
                                let st = conn.stats();
                                let quic_rtt_ms = st.path.rtt.as_secs_f64() * 1000.0;
                                let app_overhead_ms = (control_rtt_ms - quic_rtt_ms).max(0.0);
                                app_overhead_samples.push(app_overhead_ms);

                                let d_blocked = st
                                    .frame_tx
                                    .data_blocked
                                    .saturating_sub(prev_cli_diag_stats.frame_tx.data_blocked);
                                let d_sblocked = st
                                    .frame_tx
                                    .stream_data_blocked
                                    .saturating_sub(prev_cli_diag_stats.frame_tx.stream_data_blocked);
                                let d_rx_dgrams = st
                                    .udp_rx
                                    .datagrams
                                    .saturating_sub(prev_cli_diag_stats.udp_rx.datagrams);
                                let d_rx_ios = st
                                    .udp_rx
                                    .ios
                                    .saturating_sub(prev_cli_diag_stats.udp_rx.ios);
                                let d_tx_dgrams = st
                                    .udp_tx
                                    .datagrams
                                    .saturating_sub(prev_cli_diag_stats.udp_tx.datagrams);
                                let d_tx_ios = st
                                    .udp_tx
                                    .ios
                                    .saturating_sub(prev_cli_diag_stats.udp_tx.ios);
                                let gro_batch = if d_rx_ios > 0 {
                                    d_rx_dgrams as f64 / d_rx_ios as f64
                                } else {
                                    0.0
                                };
                                let gso_batch = if d_tx_ios > 0 {
                                    d_tx_dgrams as f64 / d_tx_ios as f64
                                } else {
                                    0.0
                                };
                                let queuing_delay_ms =
                                    st.path.rtt.saturating_sub(st.path.min_rtt).as_secs_f64() * 1000.0;
                                prev_cli_diag_stats = st;

                                let mut sorted = app_overhead_samples.clone();
                                sorted.sort_by(|a, b| a.total_cmp(b));
                                let p50 = sorted[sorted.len() / 2];
                                let p95 = sorted[((sorted.len() * 95) / 100).min(sorted.len() - 1)];
                                let max_ov = *sorted.last().unwrap_or(&app_overhead_ms);
                                if app_overhead_samples.len() >= 30 {
                                    app_overhead_samples.drain(..15);
                                }

                                if app_overhead_ms >= 20.0 {
                                    warn!(
                                        control_rtt_ms = format_args!("{control_rtt_ms:.2}"),
                                        quic_rtt_ms = format_args!("{quic_rtt_ms:.2}"),
                                        app_overhead_ms = format_args!("{app_overhead_ms:.2}"),
                                        p50_ms = format_args!("{p50:.2}"),
                                        p95_ms = format_args!("{p95:.2}"),
                                        max_ms = format_args!("{max_ov:.2}"),
                                        queuing_delay_ms = format_args!("{queuing_delay_ms:.2}"),
                                        data_blocked_delta = d_blocked,
                                        stream_data_blocked_delta = d_sblocked,
                                        gro_batch = format_args!("{gro_batch:.2}"),
                                        gso_batch = format_args!("{gso_batch:.2}"),
                                        "elevated control-stream latency overhead"
                                    );
                                } else {
                                    debug!(
                                        control_rtt_ms = format_args!("{control_rtt_ms:.2}"),
                                        quic_rtt_ms = format_args!("{quic_rtt_ms:.2}"),
                                        app_overhead_ms = format_args!("{app_overhead_ms:.2}"),
                                        p50_ms = format_args!("{p50:.2}"),
                                        p95_ms = format_args!("{p95:.2}"),
                                        max_ms = format_args!("{max_ov:.2}"),
                                        queuing_delay_ms = format_args!("{queuing_delay_ms:.2}"),
                                        data_blocked_delta = d_blocked,
                                        stream_data_blocked_delta = d_sblocked,
                                        gro_batch = format_args!("{gro_batch:.2}"),
                                        gso_batch = format_args!("{gso_batch:.2}"),
                                        "client control RTT & QUIC path metrics"
                                    );
                                }
                            }
                        }
                    }
                    Ok(Some(ControlMsg::VideoErrorDetected { side, kind, detail })) => {
                        emitted_error_count += 1;
                        spawn_video_error_diag_task(
                            &error_log_dir,
                            side,
                            kind,
                            detail,
                            profile.waypipe.video.clone(),
                            opts.diagnostics_ctx.as_ref(),
                            &mut seen_video_errors,
                            &mut diag_tasks,
                        );
                    }
                    Ok(Some(ControlMsg::VideoInactiveDetected { buffer_bytes })) => {
                        if !video_inactive_handled {
                            video_inactive_handled = true;
                            warn!(
                                buf_mb = format_args!("{:.2}", buffer_bytes as f64 / (1024.0 * 1024.0)),
                                "server reported waypipe --video is inactive (BufferFill/BufferDiff fallback)"
                            );
                            report_client_event(
                                &error_log_dir,
                                opts.diagnostics_ctx.as_ref(),
                                RemoteLogLevel::Warn,
                                "server",
                                "video encoding inactive",
                                &format!(
                                    "--video is configured but 0 video packets sent ({:.1} MiB compressed buffers transferred)",
                                    buffer_bytes as f64 / (1024.0 * 1024.0)
                                ),
                                false,
                            );
                            if let Some(ctx) = opts.diagnostics_ctx.clone() {
                                let video_spec = profile.waypipe.video.clone();
                                diag_tasks.spawn_blocking(move || {
                                    let should_notify = if let Some(ref app_id) = ctx.app_id {
                                        match record_video_inactive(
                                            &ctx.config_dir,
                                            &ctx.device_id,
                                            app_id,
                                            buffer_bytes,
                                            video_spec,
                                        ) {
                                            Ok(notify) => notify,
                                            Err(err) => {
                                                debug!(error = %err, "failed persisting app diagnostics");
                                                true
                                            }
                                        }
                                    } else {
                                        true
                                    };
                                    if should_notify {
                                        send_video_inactive_notification(
                                            &ctx.config_dir,
                                            &ctx.app_name,
                                            buffer_bytes,
                                            ctx.notify_bin_override.as_deref(),
                                            ctx.disable_desktop_notify,
                                        );
                                    }
                                });
                            }
                        }
                    }
                    Ok(Some(ControlMsg::RemoteLog {
                        level,
                        source,
                        message,
                    })) => {
                        if level == RemoteLogLevel::Error {
                            emitted_error_count += 1;
                        }
                        report_client_event(
                            &error_log_dir,
                            opts.diagnostics_ctx.as_ref(),
                            level,
                            &source,
                            &format!("remote log [{source}]"),
                            &message,
                            level == RemoteLogLevel::Warn && source != "video-config",
                        );
                    }
                    Ok(Some(ControlMsg::SessionExit { code })) => {
                        info!(exit_code = code, "remote session exited");
                        break code;
                    }
                    Ok(Some(ControlMsg::Error { message })) => {
                        error!(%message, "remote session error");
                        emitted_error_count += 1;
                        report_client_event(
                            &error_log_dir,
                            opts.diagnostics_ctx.as_ref(),
                            RemoteLogLevel::Error,
                            "server",
                            "remote session error",
                            &message,
                            false,
                        );
                        break 1;
                    }
                    Ok(Some(_)) => {}
                    Ok(None) => {
                        info!("control stream closed by server");
                        break 0;
                    }
                    Err(err) => {
                        let msg = format!("control stream read error: {err:#}");
                        warn!(error = %err, "control stream read error");
                        emitted_error_count += 1;
                        report_client_event(
                            &error_log_dir,
                            opts.diagnostics_ctx.as_ref(),
                            RemoteLogLevel::Error,
                            "client",
                            "control stream read error",
                            &msg,
                            false,
                        );
                        break 1;
                    }
                }
            }
            _ = maintenance_interval.tick() => {
                if let Ok(mut guard) = audio_ctx.tasks.try_lock() {
                    while guard.try_join_next().is_some() {}
                }
                {
                    let mut map = pending.lock().unwrap_or_else(|e| e.into_inner());
                    map.retain(|&ch_id, entry| {
                        let keep = entry.created_at.elapsed() < Duration::from_secs(10);
                        if !keep {
                            warn!(channel_id = ch_id, "pruned stale incomplete Phase 2 PendingChannel");
                        }
                        keep
                    });
                }
                if tracing::enabled!(tracing::Level::DEBUG)
                    && inflight_ping.is_none_or(|(_, sent_at)| sent_at.elapsed() >= Duration::from_secs(5))
                {
                    ping_nonce = ping_nonce.wrapping_add(1);
                    if ctrl_ping_tx.try_send(ControlMsg::Ping(ping_nonce)).is_ok() {
                        inflight_ping = Some((ping_nonce, Instant::now()));
                    }
                }
            }
            Some((kind, detail)) = client_video_err_rx.recv() => {
                emitted_error_count += 1;
                spawn_video_error_diag_task(
                    &error_log_dir,
                    VideoErrorSide::Client,
                    kind,
                    detail,
                    profile.waypipe.video.clone(),
                    opts.diagnostics_ctx.as_ref(),
                    &mut seen_video_errors,
                    &mut diag_tasks,
                );
            }
            Some((level, _source, message)) = client_log_rx.recv() => {
                if level == RemoteLogLevel::Error {
                    emitted_error_count += 1;
                }
                report_client_event(
                    &error_log_dir,
                    opts.diagnostics_ctx.as_ref(),
                    level,
                    "waypipe-client",
                    "waypipe client log",
                    &message,
                    level == RemoteLogLevel::Warn,
                );
            }
            Some(msg) = audio_err_rx.recv() => {
                if seen_audio_errors.insert(msg.clone()) {
                    report_client_event(
                        &error_log_dir,
                        opts.diagnostics_ctx.as_ref(),
                        RemoteLogLevel::Warn,
                        "audio",
                        "local audio warning",
                        &msg,
                        true,
                    );
                }
            }
            Some(_) = bridge_tasks.join_next(), if !bridge_tasks.is_empty() => {}
            Some(_) = diag_tasks.join_next(), if !diag_tasks.is_empty() => {}
            wait_res = waypipe_child.wait() => {
                let code = match wait_res {
                    Ok(st) => st.code().unwrap_or(1),
                    Err(_) => 1,
                };
                let msg = format!("local waypipe client exited unexpectedly (exit code {code})");
                warn!(exit_code = code, "local waypipe client exited unexpectedly");
                emitted_error_count += 1;
                report_client_event(
                    &error_log_dir,
                    opts.diagnostics_ctx.as_ref(),
                    RemoteLogLevel::Error,
                    "waypipe-client",
                    "waypipe client exited unexpectedly",
                    &msg,
                    false,
                );
                break code;
            }
            _ = sigusr1_fut => {
                match rebind_endpoint(&endpoint, bind_addr) {
                    Ok(new_addr) => {
                        info!(%new_addr, "SIGUSR1 received: rebound client UDP socket for connection migration");
                    }
                    Err(err) => warn!(error = %err, "failed to rebind client UDP socket"),
                }
            }
        }
    };

    drop(ctrl_ping_tx);
    ctrl_writer_task.abort();

    {
        let flags = audio_ctx
            .stop_flags
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for flag in flags.iter() {
            flag.store(true, Ordering::Relaxed);
        }
    }
    audio_ctx.tasks.lock().await.abort_all();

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

    conn.close(0u32.into(), b"session finished");
    stop_waypipe_child(&mut waypipe_child).await;
    let tail_lines: Vec<String> = if let Some(handle) = client_stderr_task {
        tokio::time::timeout(Duration::from_millis(500), handle)
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    while let Ok((kind, detail)) = client_video_err_rx.try_recv() {
        emitted_error_count += 1;
        spawn_video_error_diag_task(
            &error_log_dir,
            VideoErrorSide::Client,
            kind,
            detail,
            profile.waypipe.video.clone(),
            opts.diagnostics_ctx.as_ref(),
            &mut seen_video_errors,
            &mut diag_tasks,
        );
    }
    while let Ok((level, _source, message)) = client_log_rx.try_recv() {
        if level == RemoteLogLevel::Error {
            emitted_error_count += 1;
        }
        report_client_event(
            &error_log_dir,
            opts.diagnostics_ctx.as_ref(),
            level,
            "waypipe-client",
            "waypipe client log",
            &message,
            level == RemoteLogLevel::Warn,
        );
    }
    while let Ok(msg) = audio_err_rx.try_recv() {
        if seen_audio_errors.insert(msg.clone()) {
            report_client_event(
                &error_log_dir,
                opts.diagnostics_ctx.as_ref(),
                RemoteLogLevel::Warn,
                "audio",
                "local audio warning",
                &msg,
                true,
            );
        }
    }
    if exit_code != 0 && emitted_error_count == 0 && !tail_lines.is_empty() {
        let joined = tail_lines.join(" | ");
        report_client_event(
            &error_log_dir,
            opts.diagnostics_ctx.as_ref(),
            RemoteLogLevel::Error,
            "waypipe-client",
            &format!("waypipe client exited with code {exit_code}"),
            &joined,
            false,
        );
    }
    flush_diag_tasks(&mut diag_tasks).await;
    Ok(exit_code)
}

#[allow(clippy::too_many_arguments)]
async fn dispatch_client_stream(
    conn: Connection,
    send: SendStream,
    mut recv: RecvStream,
    client_sock_path: PathBuf,
    pending: Arc<StdMutex<HashMap<u64, PendingChannel>>>,
    bulk_threshold_bytes: Arc<AtomicUsize>,
    lane_priorities: watch::Receiver<[i32; 4]>,
    audio_ctx: ClientAudioDispatchCtx,
) -> Result<()> {
    let mut mode_byte = [0u8; 1];
    recv.read_exact(&mut mode_byte)
        .await
        .context("failed reading stream mode tag")?;

    match mode_byte[0] {
        MODE_SINGLE_STREAM => {
            let mut ch_buf = [0u8; 8];
            recv.read_exact(&mut ch_buf)
                .await
                .context("failed reading Phase 1 channel_id")?;
            let channel_id = u64::from_le_bytes(ch_buf);
            let uds = connect_uds_with_retry(&client_sock_path).await?;
            if let Err(err) = bridge_uds_and_quic_v1(uds, send, recv).await {
                let st = conn.stats();
                warn!(
                    channel_id,
                    error = %format!("{err:#}"),
                    rtt_ms = st.path.rtt.as_millis() as u64,
                    cwnd = st.path.cwnd,
                    lost_packets = st.path.lost_packets,
                    "Phase 1 client bridge ended"
                );
            }
        }
        MODE_MULTI_STREAM => {
            let mut hdr_buf = [0u8; 9];
            recv.read_exact(&mut hdr_buf)
                .await
                .context("failed reading Phase 2 lane header")?;
            let lane = StreamLane::from_u8(hdr_buf[0])
                .ok_or_else(|| anyhow!("unknown Phase 2 lane id {}", hdr_buf[0]))?;
            let channel_id = u64::from_le_bytes(hdr_buf[1..9].try_into().unwrap());

            let ready_pair = {
                let mut map = pending.lock().unwrap_or_else(|e| e.into_inner());
                let entry = map.entry(channel_id).or_default();
                entry.insert(lane, (send, recv))?;
                let complete = entry.take_complete();
                if complete.is_some() {
                    map.remove(&channel_id);
                }
                complete
            };

            if let Some((core_lane, pipe_lane)) = ready_pair {
                let uds = connect_uds_with_retry(&client_sock_path).await?;
                if let Err(err) = bridge_uds_and_quic_v2_with_control(
                    uds,
                    core_lane,
                    pipe_lane,
                    false,
                    channel_id,
                    bulk_threshold_bytes,
                    Some(lane_priorities),
                )
                .await
                {
                    let st = conn.stats();
                    warn!(
                        channel_id,
                        error = %format!("{err:#}"),
                        rtt_ms = st.path.rtt.as_millis() as u64,
                        cwnd = st.path.cwnd,
                        lost_packets = st.path.lost_packets,
                        congestion_events = st.path.congestion_events,
                        "Phase 2 client bridge ended"
                    );
                }
            }
        }
        MODE_AUDIO_PULSE => {
            let mut ch_buf = [0u8; 8];
            recv.read_exact(&mut ch_buf)
                .await
                .context("failed reading Audio Method A channel_id")?;
            let channel_id = u64::from_le_bytes(ch_buf);
            let pulse_sock = match audio_ctx.pulse_sock.as_deref() {
                Some(p) => p,
                None => {
                    let msg = "received Audio Method A stream without local PulseAudio socket".to_string();
                    let _ = audio_ctx.audio_err_tx.try_send(msg.clone());
                    bail!("{msg}");
                }
            };
            let uds = match connect_uds_with_retry(pulse_sock).await {
                Ok(u) => u,
                Err(err) => {
                    let msg = format!(
                        "failed connecting to local PulseAudio/PipeWire socket {}: {err:#}",
                        pulse_sock.display()
                    );
                    let _ = audio_ctx.audio_err_tx.try_send(msg);
                    return Err(err);
                }
            };
            if let Err(err) = bridge_audio_pulse_stream(uds, send, recv).await {
                debug!(audio_channel_id = channel_id, error = %err, "client PulseAudio bridge ended");
            }
        }
        MODE_AUDIO_OPUS => {
            let mut mic_flag = [0u8; 1];
            recv.read_exact(&mut mic_flag)
                .await
                .context("failed reading Audio Method B mic flag")?;
            let server_mic_enabled = mic_flag[0] != 0;

            let (spk_tx, spk_stop) = spawn_pulse_playback_thread_with_err(
                None,
                "qwp-client-speaker-play",
                Some(audio_ctx.audio_err_tx.clone()),
            );
            let mic_spawned = (server_mic_enabled && audio_ctx.mic_enabled).then(|| {
                spawn_pulse_record_thread_with_err(
                    None,
                    "qwp-client-mic-cap",
                    Some(audio_ctx.audio_err_tx.clone()),
                )
            });
            {
                let mut flags = audio_ctx
                    .stop_flags
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                flags.push(spk_stop);
                if let Some((_, ref mic_stop)) = mic_spawned {
                    flags.push(Arc::clone(mic_stop));
                }
            }

            let mut audio_guard = audio_ctx.tasks.lock().await;
            audio_guard.spawn(async move {
                if let Err(err) = decode_quic_to_pcm_channel(recv, spk_tx).await {
                    debug!(error = %err, "client Opus speaker playback ended");
                }
            });

            if let Some((mic_rx, _)) = mic_spawned {
                let initial_ctrl = audio_ctx.initial_ctrl;
                let prio_rx = audio_ctx.prio_rx;
                audio_guard.spawn(async move {
                    if let Err(err) = encode_pcm_channel_to_quic_with_control(
                        mic_rx,
                        send,
                        initial_ctrl,
                        true,
                        None,
                        Some(prio_rx),
                    )
                    .await
                    {
                        debug!(error = %err, "client Opus mic capture ended");
                    }
                });
            } else {
                let mut send = send;
                let _ = send.finish();
            }
        }
        MODE_AUDIO_OPUS_DGRAM => {
            let mut mic_flag = [0u8; 1];
            recv.read_exact(&mut mic_flag)
                .await
                .context("failed reading Audio Method B datagram mic flag")?;
            let server_mic_enabled = mic_flag[0] != 0;

            let (spk_q, spk_stop) = spawn_pulse_playback_queue_with_err(
                None,
                "qwp-client-speaker-play",
                Some(audio_ctx.audio_err_tx.clone()),
            );
            let mic_spawned = (server_mic_enabled && audio_ctx.mic_enabled).then(|| {
                spawn_pulse_record_queue_with_err(
                    None,
                    "qwp-client-mic-cap",
                    Some(audio_ctx.audio_err_tx.clone()),
                )
            });
            {
                let mut flags = audio_ctx
                    .stop_flags
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                flags.push(spk_stop);
                if let Some((_, ref mic_stop)) = mic_spawned {
                    flags.push(Arc::clone(mic_stop));
                }
            }

            let conn_rx = conn.clone();
            let mut audio_guard = audio_ctx.tasks.lock().await;
            audio_guard.spawn(async move {
                if let Err(err) = decode_datagrams_to_pcm_queue(
                    conn_rx,
                    recv,
                    OPUS_DGRAM_DIR_SPEAKER,
                    spk_q,
                )
                .await
                {
                    debug!(error = %err, "client Opus speaker datagram playback ended");
                }
            });

            if let Some((mic_q, _)) = mic_spawned {
                let initial_ctrl = audio_ctx.initial_ctrl;
                audio_guard.spawn(async move {
                    if let Err(err) = encode_pcm_queue_to_datagrams_with_control(
                        conn,
                        send,
                        OPUS_DGRAM_DIR_MIC,
                        mic_q,
                        initial_ctrl,
                        true,
                        None,
                    )
                    .await
                    {
                        debug!(error = %err, "client Opus mic datagram capture ended");
                    }
                });
            } else {
                let mut send = send;
                let _ = send.finish();
            }
        }
        other => bail!("unknown channel mode tag {other:#x}"),
    }

    Ok(())
}

fn spawn_waypipe_client(
    waypipe_bin: &Path,
    client_sock_path: &Path,
    waypipe: &WaypipeSettings,
    no_gpu: bool,
    waypipe_debug: bool,
    local_wayland_display: Option<&str>,
) -> Result<Child> {
    let check_wayland = waypipe_bin.file_name().and_then(|n| n.to_str()) == Some("waypipe");
    if check_wayland
        && local_wayland_display.is_none()
        && std::env::var_os("WAYLAND_DISPLAY").is_none_or(|v| v.is_empty())
    {
        bail!(
            "WAYLAND_DISPLAY is not set (a Wayland compositor session is required to display remote applications)"
        );
    }

    let mut cmd = Command::new(waypipe_bin);
    cmd.arg("-s")
        .arg(client_sock_path)
        .arg("-c")
        .arg(&waypipe.compress);
    if waypipe_debug {
        cmd.arg("-d");
    }
    if no_gpu {
        cmd.arg("--no-gpu");
    }
    if let Some(ref video) = waypipe.video {
        cmd.arg("--video").arg(video);
    }
    if let Some(threads) = waypipe.threads {
        cmd.arg("--threads").arg(threads.to_string());
    }
    if let Some(local_wl) = local_wayland_display {
        cmd.env("WAYLAND_DISPLAY", local_wl);
    }
    cmd.arg("client")
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);

    cmd.spawn().map_err(|err| {
        if err.kind() == ErrorKind::NotFound {
            anyhow!(
                "waypipe binary '{}' not found locally (install waypipe or pass --waypipe-bin)",
                waypipe_bin.display()
            )
        } else {
            anyhow!(err).context(format!(
                "failed to spawn waypipe client ({})",
                waypipe_bin.display()
            ))
        }
    })
}

async fn wait_for_waypipe_client_socket(child: &mut Child, sock_path: &Path) -> Result<()> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if sock_path.exists() {
            return Ok(());
        }
        if let Some(status) = child
            .try_wait()
            .context("failed checking waypipe client process status")?
        {
            bail!("waypipe client exited before creating socket (status: {status})");
        }
        if tokio::time::Instant::now() >= deadline {
            bail!(
                "timed out waiting for waypipe client socket at {}",
                sock_path.display()
            );
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn connect_uds_with_retry(sock_path: &Path) -> Result<UnixStream> {
    for attempt in 0..20 {
        match UnixStream::connect(sock_path).await {
            Ok(stream) => return Ok(stream),
            Err(err) if err.kind() == ErrorKind::ConnectionRefused && attempt < 19 => {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Err(err) => {
                return Err(err).with_context(|| {
                    format!("failed connecting to waypipe client UDS at {}", sock_path.display())
                });
            }
        }
    }
    unreachable!()
}
