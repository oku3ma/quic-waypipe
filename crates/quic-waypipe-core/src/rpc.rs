use std::net::SocketAddr;
use std::path::Path;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use tracing::debug;

use crate::control::{
    read_control_msg, write_control_msg, ControlMsg, RemoteAppIcon, RemoteDesktopApp,
};
use crate::profile::{NetworkProfile, ProfilePreset};
use crate::tls::build_client_config_with_settings;
use crate::transport::{
    build_client_endpoint, connect_with_timeout, unspecified_bind_addr, QUIC_CONNECT_TIMEOUT_DEFAULT,
};

const ONESHOT_RPC_TIMEOUT: Duration = Duration::from_secs(15);
const PROBE_RPC_TIMEOUT: Duration = Duration::from_secs(3);

#[allow(clippy::too_many_arguments)]
async fn send_oneshot_control_request(
    connect: SocketAddr,
    server_name: &str,
    cert: &Path,
    key: &Path,
    server_ca: &Path,
    req: &ControlMsg,
    close_reason: &[u8],
    timeout: Duration,
) -> Result<Option<ControlMsg>> {
    let quic_settings = NetworkProfile::from_preset(ProfilePreset::Wan).quic;
    let client_cfg = build_client_config_with_settings(cert, key, server_ca, &quic_settings)?;
    let bind_addr = unspecified_bind_addr(connect.is_ipv6());
    let endpoint = build_client_endpoint(bind_addr, client_cfg)?;

    debug!(%connect, %server_name, "starting one-shot QUIC control RPC");

    let connect_timeout = timeout.min(QUIC_CONNECT_TIMEOUT_DEFAULT);
    let rpc_fut = async {
        let conn = connect_with_timeout(
            &endpoint,
            connect,
            server_name,
            connect_timeout,
            "QUIC mTLS connection to server failed (check server status or reissue certificates)",
        )
        .await?;

        let (mut ctrl_send, mut ctrl_recv) = conn
            .open_bi()
            .await
            .context("failed opening control stream")?;

        write_control_msg(&mut ctrl_send, req).await?;
        let _ = ctrl_send.finish();
        let reply = read_control_msg(&mut ctrl_recv).await?;
        conn.close(0u32.into(), close_reason);
        Ok::<Option<ControlMsg>, anyhow::Error>(reply)
    };

    let reply = tokio::time::timeout(timeout, rpc_fut)
        .await
        .context("QUIC one-shot control RPC timed out")??;
    let _ = tokio::time::timeout(Duration::from_millis(250), endpoint.wait_idle()).await;
    debug!(%connect, %server_name, "completed one-shot QUIC control RPC");
    Ok(reply)
}

/// Connect to a remote `quic-waypipe-server` over mTLS and fetch its `.desktop` application list.
pub async fn fetch_remote_apps(
    connect: SocketAddr,
    server_name: &str,
    cert: &Path,
    key: &Path,
    server_ca: &Path,
) -> Result<Vec<RemoteDesktopApp>> {
    let reply = send_oneshot_control_request(
        connect,
        server_name,
        cert,
        key,
        server_ca,
        &ControlMsg::ListAppsRequest,
        b"list_apps done",
        ONESHOT_RPC_TIMEOUT,
    )
    .await?;

    match reply {
        Some(ControlMsg::ListAppsResponse { apps }) => Ok(apps),
        Some(ControlMsg::Error { message }) => bail!("server error: {message}"),
        other => bail!("unexpected control response while fetching remote apps: {other:?}"),
    }
}

/// Connect to a remote `quic-waypipe-server` over mTLS and fetch an application's icon payload.
pub async fn fetch_remote_app_icon(
    connect: SocketAddr,
    server_name: &str,
    cert: &Path,
    key: &Path,
    server_ca: &Path,
    app_id: &str,
) -> Result<Option<RemoteAppIcon>> {
    let reply = send_oneshot_control_request(
        connect,
        server_name,
        cert,
        key,
        server_ca,
        &ControlMsg::FetchAppIconRequest {
            app_id: app_id.to_string(),
        },
        b"fetch_icon done",
        ONESHOT_RPC_TIMEOUT,
    )
    .await?;

    match reply {
        Some(ControlMsg::FetchAppIconResponse { icon }) => Ok(icon),
        Some(ControlMsg::Error { message }) => bail!("server error: {message}"),
        other => bail!("unexpected control response while fetching remote app icon: {other:?}"),
    }
}

/// Query the remote `quic-waypipe-server` for currently running session count and app labels.
pub async fn fetch_active_sessions(
    connect: SocketAddr,
    server_name: &str,
    cert: &Path,
    key: &Path,
    server_ca: &Path,
) -> Result<(usize, Vec<String>)> {
    let reply = send_oneshot_control_request(
        connect,
        server_name,
        cert,
        key,
        server_ca,
        &ControlMsg::GetActiveSessionsRequest,
        b"active_sessions done",
        PROBE_RPC_TIMEOUT,
    )
    .await?;

    match reply {
        Some(ControlMsg::GetActiveSessionsResponse { count, labels }) => Ok((count, labels)),
        Some(ControlMsg::Error { message }) => bail!("server error: {message}"),
        other => bail!("unexpected control response while querying active sessions: {other:?}"),
    }
}
