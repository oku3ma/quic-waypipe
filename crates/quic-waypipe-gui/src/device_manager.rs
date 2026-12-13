use std::collections::HashMap;
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context, Result};

use quic_waypipe_core::config::{
    create_private_dir_all, default_config_dir, sanitize_id, AppQuicOptions, DeviceQuicOptions,
    DevicesConfigFile, InstalledAppConfig, RemoteDevice, CONFIG_FILENAME, CONFIG_TMP_FILENAME,
};
use quic_waypipe_core::control::{RemoteAppIcon, RemoteDesktopApp};

use crate::desktop_install::{
    default_local_applications_dir, install_local_app_icon, install_local_desktop_entry_in_dir,
    uninstall_all_device_desktop_entries_in_dir, uninstall_all_device_icons_excluding,
    uninstall_local_app_icon, uninstall_local_desktop_entry_in_dir,
};
use crate::keygen::generate_keypair_files_with_sans;

pub const REMOTE_PROVISION_OK_MARKER: &str = "QWP_PROVISION_OK";

/// Parameters required to add and provision a new remote device over SSH.
#[derive(Debug, Clone)]
pub struct AddDeviceRequest {
    pub name: String,
    pub host: String,
    pub quic_port: u16,
    pub ssh_user: String,
    pub ssh_port: u16,
    pub server_name: Option<String>,
    pub remote_bin: Option<String>,
}

/// SSH authentication parameters provided by the user for provisioning, starting, re-issuing, or removal.
#[derive(Debug, Clone)]
pub struct SshAuth {
    pub password: Option<String>,
    pub ssh_bin: PathBuf,
    pub strict_host_key_checking: bool,
}

impl Default for SshAuth {
    fn default() -> Self {
        Self {
            password: None,
            ssh_bin: PathBuf::from("ssh"),
            strict_host_key_checking: false,
        }
    }
}

struct AskpassTempScript(PathBuf);

impl Drop for AskpassTempScript {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn create_askpass_helper() -> Result<AskpassTempScript> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let path = std::env::temp_dir().join(format!("qwp-askpass-{}-{nanos}.sh", std::process::id()));
    let script = "#!/bin/sh\nprintf '%s\\n' \"$QWP_SSH_ASKPASS_SECRET\"\n";
    fs::write(&path, script)
        .with_context(|| format!("failed creating temporary askpass script {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).with_context(|| {
            format!(
                "failed setting 0700 permissions on askpass script {}",
                path.display()
            )
        })?;
    }
    Ok(AskpassTempScript(path))
}

fn shell_quote(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 2);
    out.push('\'');
    for ch in raw.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

/// Validate that SSH `host` and `ssh_user` cannot inject SSH options (`-...`) or target syntax (`@`).
pub fn validate_ssh_host_and_user(host: &str, ssh_user: &str) -> Result<()> {
    let host = host.trim();
    let user = ssh_user.trim();
    if host.is_empty() {
        bail!("remote host/IP must not be empty");
    }
    if user.is_empty() {
        bail!("SSH username must not be empty");
    }
    for (label, val) in [("remote host/IP", host), ("SSH username", user)] {
        if val.starts_with('-') {
            bail!("{label} must not start with '-'");
        }
        if val
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '@' | '/' | '\\'))
        {
            bail!("{label} contains invalid characters");
        }
    }
    Ok(())
}

const SSH_CONNECT_TIMEOUT_SECS: u64 = 5;

/// Execute a POSIX shell script on the remote host via `/usr/bin/ssh`, forwarding any password
/// securely through `SSH_ASKPASS` without leaking it into CLI arguments.
/// When `password` is `None`, OpenSSH automatically selects configured SSH keys / `ssh-agent`.
pub fn run_ssh_script(
    host: &str,
    ssh_port: u16,
    ssh_user: &str,
    auth: &SshAuth,
    remote_script: &str,
) -> Result<String> {
    validate_ssh_host_and_user(host, ssh_user)?;

    let mut cmd = Command::new(&auth.ssh_bin);
    cmd.arg("-p")
        .arg(ssh_port.to_string())
        .arg("-o")
        .arg(format!("ConnectTimeout={SSH_CONNECT_TIMEOUT_SECS}"))
        .arg("-o")
        .arg("ServerAliveInterval=10")
        .arg("-o")
        .arg("ServerAliveCountMax=3")
        .arg("-o")
        .arg(if auth.strict_host_key_checking {
            "StrictHostKeyChecking=yes"
        } else {
            "StrictHostKeyChecking=accept-new"
        })
        .arg("-T");

    let _askpass_guard = if let Some(ref password) = auth.password {
        let helper = create_askpass_helper()?;
        cmd.arg("-o").arg("BatchMode=no");
        cmd.env("SSH_ASKPASS", &helper.0);
        cmd.env("SSH_ASKPASS_REQUIRE", "force");
        cmd.env("DISPLAY", "qwp-askpass:0");
        cmd.env("QWP_SSH_ASKPASS_SECRET", password);
        Some(helper)
    } else {
        cmd.arg("-o").arg("BatchMode=yes");
        None
    };

    let target = format!("{}@{}", ssh_user.trim(), host.trim());
    cmd.arg("--")
        .arg(&target)
        .arg("sh -s")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().map_err(|err| {
        if err.kind() == ErrorKind::NotFound {
            anyhow!(
                "SSH client '{}' was not found in PATH (please install OpenSSH client)",
                auth.ssh_bin.display()
            )
        } else {
            anyhow!(err).context(format!(
                "failed to invoke SSH client ({}) for {}",
                auth.ssh_bin.display(),
                target
            ))
        }
    })?;

    let mut write_err_opt: Option<std::io::Error> = None;
    if let Some(mut stdin) = child.stdin.take() {
        if let Err(err) = stdin.write_all(remote_script.as_bytes()) {
            if err.kind() != ErrorKind::BrokenPipe {
                drop(stdin);
                let _ = child.kill();
                let _ = child.wait();
                return Err(err).context("failed sending provisioning script to SSH stdin");
            }
            // BrokenPipe usually means `ssh` exited early (auth failure, host unreachable,
            // connection refused) and wrote its real diagnostic onto stderr; collect it below.
            write_err_opt = Some(err);
        }
    }

    let output = child
        .wait_with_output()
        .context("failed waiting for SSH process")?;
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();

    if !output.status.success() {
        let code = output.status.code().unwrap_or(1);
        let detail = if !stderr.trim().is_empty() {
            stderr.trim().to_string()
        } else if !stdout.trim().is_empty() {
            stdout.trim().to_string()
        } else if let Some(ref werr) = write_err_opt {
            format!("SSH terminated while sending script: {werr}")
        } else {
            "no diagnostic output from remote host".to_string()
        };
        bail!("SSH remote error (exit {code}): {detail}");
    }

    if let Some(werr) = write_err_opt {
        return Err(werr).context("failed sending provisioning script to SSH stdin");
    }

    Ok(stdout)
}

fn build_systemd_helper_snippet() -> &'static str {
    r#"SYSTEMCTL_BIN="${QWP_SYSTEMCTL_BIN:-systemctl}"
SYSTEMD_UNIT="${QWP_SYSTEMD_UNIT:-quic-waypipe-server.service}"
USE_SYSTEMD=0
WAS_SYSTEMD_ACTIVE=0

detect_systemd_service() {
  if [ "${QWP_DISABLE_SYSTEMD:-0}" = "1" ]; then
    return 0
  fi
  if [ -z "${XDG_RUNTIME_DIR:-}" ] && [ -d "/run/user/$(id -u)" ]; then
    export XDG_RUNTIME_DIR="/run/user/$(id -u)"
  fi
  if [ -z "${DBUS_SESSION_BUS_ADDRESS:-}" ] && [ -S "${XDG_RUNTIME_DIR:-}/bus" ]; then
    export DBUS_SESSION_BUS_ADDRESS="unix:path=${XDG_RUNTIME_DIR}/bus"
  fi
  if ! command -v "$SYSTEMCTL_BIN" >/dev/null 2>&1 && [ ! -x "$SYSTEMCTL_BIN" ]; then
    return 0
  fi
  if "$SYSTEMCTL_BIN" --user is-active --quiet "$SYSTEMD_UNIT" 2>/dev/null; then
    USE_SYSTEMD=1
    WAS_SYSTEMD_ACTIVE=1
  elif "$SYSTEMCTL_BIN" --user is-enabled --quiet "$SYSTEMD_UNIT" 2>/dev/null; then
    USE_SYSTEMD=1
  fi
}
"#
}

fn build_stop_servers_snippet(quic_port: u16) -> String {
    format!(
        r#"PORT={quic_port}
STOPPED_PREV=0

stop_pid() {{
  P="$1"
  [ -n "$P" ] || return 0
  case "$P" in
    *[!0-9]*) return 0 ;;
  esac
  if kill -0 "$P" 2>/dev/null; then
    STOPPED_PREV=1
    kill "$P" 2>/dev/null || true
    i=0
    while [ "$i" -lt 25 ] && kill -0 "$P" 2>/dev/null; do
      sleep 0.1
      i=$((i + 1))
    done
    if kill -0 "$P" 2>/dev/null; then
      kill -9 "$P" 2>/dev/null || true
      sleep 0.1
    fi
  fi
}}

stop_existing_servers() {{
  if [ "$USE_SYSTEMD" -eq 1 ]; then
    "$SYSTEMCTL_BIN" --user stop "$SYSTEMD_UNIT" 2>/dev/null || true
  fi
  if [ -f "$DIR/server.pid" ]; then
    OLD_PID=$(cat "$DIR/server.pid" 2>/dev/null || true)
    stop_pid "$OLD_PID"
    rm -f "$DIR/server.pid"
  fi
  PORT_PIDS=""
  if command -v ss >/dev/null 2>&1; then
    PORT_PIDS=$(ss -H -u -l -n -p "sport = :$PORT" 2>/dev/null | sed -n 's/.*"quic-waypipe[^"]*"[^)]*pid=\([0-9][0-9]*\).*/\1/p' | sort -u || true)
  elif command -v ps >/dev/null 2>&1; then
    PORT_PIDS=$(ps -u "$(id -u)" -o pid=,args= 2>/dev/null | awk -v self="$$" -v parent="$PPID" -v port=":$PORT" '$1 != self && $1 != parent && (/quic-waypipe-server/ || (/quic-waypipe/ && /server/)) && (index($0, port) > 0 || (port == ":4433" && index($0, "--listen") == 0)) {{ print $1 }}' | sort -u || true)
  fi
  for P in $PORT_PIDS; do
    stop_pid "$P"
  done
}}
"#
    )
}

fn build_provision_remote_script(
    quic_port: u16,
    remote_bin: &str,
    server_cert_pem: &str,
    server_key_pem: &str,
    client_cert_pem: &str,
) -> String {
    let bin_q = shell_quote(remote_bin);
    let listen_q = shell_quote(&format!("0.0.0.0:{quic_port}"));
    let systemd_helper = build_systemd_helper_snippet();
    let stop_snippet = build_stop_servers_snippet(quic_port);
    format!(
        r#"set -eu
{systemd_helper}
detect_systemd_service

REMOTE_BIN={bin_q}
if [ "$USE_SYSTEMD" -ne 1 ]; then
  if [ -e "$REMOTE_BIN" ] && [ ! -x "$REMOTE_BIN" ]; then
    echo "remote quic-waypipe-server binary is not executable: $REMOTE_BIN" >&2
    exit 126
  fi
  if ! command -v "$REMOTE_BIN" >/dev/null 2>&1 && [ ! -x "$REMOTE_BIN" ]; then
    echo "remote quic-waypipe-server binary not found: $REMOTE_BIN" >&2
    exit 127
  fi
fi

BASE="${{QWP_REMOTE_CONFIG_DIR:-${{XDG_CONFIG_HOME:-$HOME/.config}}/quic-waypipe}}"
DIR="$BASE/server"
mkdir -p "$DIR"
chmod 700 "$DIR"

{stop_snippet}
STAGING="$DIR/.staging.$$"
BACKUP="$DIR/.backup.$$"
COMMITTED=0
SWAPPED=0
HAD_BACKUP=0
NEW_PID=""

cleanup() {{
  rc=$?
  trap - EXIT INT TERM HUP
  set +e
  if [ "$COMMITTED" -ne 1 ]; then
    if [ "$USE_SYSTEMD" -ne 1 ] && [ -n "$NEW_PID" ] && kill -0 "$NEW_PID" 2>/dev/null; then
      kill "$NEW_PID" 2>/dev/null || true
      sleep 0.1
      kill -9 "$NEW_PID" 2>/dev/null || true
    fi
    if [ "$HAD_BACKUP" -eq 1 ]; then
      if [ "$SWAPPED" -eq 1 ]; then
        [ -f "$BACKUP/server-cert.pem" ] && mv -f "$BACKUP/server-cert.pem" "$DIR/server-cert.pem"
        if [ -f "$BACKUP/server-key.pem" ]; then
          mv -f "$BACKUP/server-key.pem" "$DIR/server-key.pem"
          chmod 600 "$DIR/server-key.pem"
        fi
        [ -f "$BACKUP/client-cert.pem" ] && mv -f "$BACKUP/client-cert.pem" "$DIR/client-cert.pem"
      fi
      if [ "$USE_SYSTEMD" -eq 1 ]; then
        if [ "$WAS_SYSTEMD_ACTIVE" -eq 1 ]; then
          "$SYSTEMCTL_BIN" --user restart "$SYSTEMD_UNIT" >/dev/null 2>&1 || true
        else
          "$SYSTEMCTL_BIN" --user stop "$SYSTEMD_UNIT" >/dev/null 2>&1 || true
        fi
      elif [ "$STOPPED_PREV" -eq 1 ]; then
        nohup "$REMOTE_BIN" \
          --config-dir "$BASE" \
          --listen {listen_q} \
          >> "$DIR/server.log" 2>&1 < /dev/null &
        echo "$!" > "$DIR/server.pid"
      fi
    else
      if [ "$USE_SYSTEMD" -eq 1 ]; then
        "$SYSTEMCTL_BIN" --user stop "$SYSTEMD_UNIT" >/dev/null 2>&1 || true
      fi
      if [ "$SWAPPED" -eq 1 ]; then
        rm -f "$DIR/server-cert.pem" "$DIR/server-key.pem" "$DIR/client-cert.pem" "$DIR/server.pid" "$DIR/server.log"
        rmdir "$DIR" 2>/dev/null || true
      fi
    fi
  fi
  rm -rf "$STAGING" "$BACKUP"
  exit "$rc"
}}
trap cleanup EXIT INT TERM HUP

mkdir -p "$STAGING"
chmod 700 "$STAGING"

cat > "$STAGING/server-cert.pem" <<'__QWP_EOF_SCERT__'
{server_cert_pem}
__QWP_EOF_SCERT__

cat > "$STAGING/server-key.pem" <<'__QWP_EOF_SKEY__'
{server_key_pem}
__QWP_EOF_SKEY__
chmod 600 "$STAGING/server-key.pem"

cat > "$STAGING/client-cert.pem" <<'__QWP_EOF_CCERT__'
{client_cert_pem}
__QWP_EOF_CCERT__

if [ ! -s "$STAGING/server-cert.pem" ] || [ ! -s "$STAGING/server-key.pem" ] || [ ! -s "$STAGING/client-cert.pem" ]; then
  echo "failed staging remote certificate files" >&2
  exit 1
fi

if [ -f "$DIR/server-cert.pem" ] && [ -f "$DIR/server-key.pem" ] && [ -f "$DIR/client-cert.pem" ]; then
  mkdir -p "$BACKUP"
  chmod 700 "$BACKUP"
  cp -p "$DIR/server-cert.pem" "$BACKUP/server-cert.pem"
  cp -p "$DIR/server-key.pem" "$BACKUP/server-key.pem"
  chmod 600 "$BACKUP/server-key.pem"
  cp -p "$DIR/client-cert.pem" "$BACKUP/client-cert.pem"
  HAD_BACKUP=1
fi

stop_existing_servers

mv -f "$STAGING/server-cert.pem" "$DIR/server-cert.pem"
mv -f "$STAGING/server-key.pem" "$DIR/server-key.pem"
chmod 600 "$DIR/server-key.pem"
mv -f "$STAGING/client-cert.pem" "$DIR/client-cert.pem"
SWAPPED=1

if [ "$USE_SYSTEMD" -eq 1 ]; then
  if ! "$SYSTEMCTL_BIN" --user restart "$SYSTEMD_UNIT"; then
    if [ "$SYSTEMCTL_BIN" = "systemctl" ] && command -v journalctl >/dev/null 2>&1; then
      journalctl --user -u "$SYSTEMD_UNIT" -n 20 --no-pager >&2 || true
    fi
    exit 1
  fi
  i=0
  while [ "$i" -lt 4 ]; do
    sleep 0.1
    if ! "$SYSTEMCTL_BIN" --user is-active --quiet "$SYSTEMD_UNIT"; then
      echo "remote systemd service $SYSTEMD_UNIT failed to stay active:" >&2
      if [ "$SYSTEMCTL_BIN" = "systemctl" ] && command -v journalctl >/dev/null 2>&1; then
        journalctl --user -u "$SYSTEMD_UNIT" -n 20 --no-pager >&2 || true
      fi
      exit 1
    fi
    i=$((i + 1))
  done
else
  nohup "$REMOTE_BIN" \
    --config-dir "$BASE" \
    --listen {listen_q} \
    > "$DIR/server.log" 2>&1 < /dev/null &
  NEW_PID=$!
  echo "$NEW_PID" > "$DIR/server.pid"

  i=0
  while [ "$i" -lt 4 ]; do
    sleep 0.1
    if ! kill -0 "$NEW_PID" 2>/dev/null; then
      echo "remote quic-waypipe-server exited unexpectedly:" >&2
      cat "$DIR/server.log" >&2 || true
      exit 1
    fi
    i=$((i + 1))
  done
fi

COMMITTED=1
printf '%s\n' '{REMOTE_PROVISION_OK_MARKER}'
"#
    )
}

fn build_start_remote_server_script(
    quic_port: u16,
    remote_bin: &str,
) -> String {
    let bin_q = shell_quote(remote_bin);
    let listen_q = shell_quote(&format!("0.0.0.0:{quic_port}"));
    let systemd_helper = build_systemd_helper_snippet();
    let stop_snippet = build_stop_servers_snippet(quic_port);
    format!(
        r#"set -eu
BASE="${{QWP_REMOTE_CONFIG_DIR:-${{XDG_CONFIG_HOME:-$HOME/.config}}/quic-waypipe}}"
DIR="$BASE/server"

if [ ! -s "$DIR/server-cert.pem" ] || [ ! -s "$DIR/server-key.pem" ] || [ ! -s "$DIR/client-cert.pem" ]; then
  echo "missing remote certificates in $DIR (run certificate reissue first)" >&2
  exit 1
fi

{systemd_helper}
detect_systemd_service

REMOTE_BIN={bin_q}
if [ "$USE_SYSTEMD" -ne 1 ]; then
  if [ -e "$REMOTE_BIN" ] && [ ! -x "$REMOTE_BIN" ]; then
    echo "remote quic-waypipe-server binary is not executable: $REMOTE_BIN" >&2
    exit 126
  fi
  if ! command -v "$REMOTE_BIN" >/dev/null 2>&1 && [ ! -x "$REMOTE_BIN" ]; then
    echo "remote quic-waypipe-server binary not found: $REMOTE_BIN" >&2
    exit 127
  fi
fi

{stop_snippet}
stop_existing_servers

if [ "$USE_SYSTEMD" -eq 1 ]; then
  if ! "$SYSTEMCTL_BIN" --user restart "$SYSTEMD_UNIT"; then
    if [ "$SYSTEMCTL_BIN" = "systemctl" ] && command -v journalctl >/dev/null 2>&1; then
      journalctl --user -u "$SYSTEMD_UNIT" -n 20 --no-pager >&2 || true
    fi
    exit 1
  fi
  i=0
  while [ "$i" -lt 4 ]; do
    sleep 0.1
    if ! "$SYSTEMCTL_BIN" --user is-active --quiet "$SYSTEMD_UNIT"; then
      echo "remote systemd service $SYSTEMD_UNIT failed to stay active:" >&2
      if [ "$SYSTEMCTL_BIN" = "systemctl" ] && command -v journalctl >/dev/null 2>&1; then
        journalctl --user -u "$SYSTEMD_UNIT" -n 20 --no-pager >&2 || true
      fi
      exit 1
    fi
    i=$((i + 1))
  done
else
  nohup "$REMOTE_BIN" \
    --config-dir "$BASE" \
    --listen {listen_q} \
    > "$DIR/server.log" 2>&1 < /dev/null &
  NEW_PID=$!
  echo "$NEW_PID" > "$DIR/server.pid"

  i=0
  while [ "$i" -lt 4 ]; do
    sleep 0.1
    if ! kill -0 "$NEW_PID" 2>/dev/null; then
      echo "remote quic-waypipe-server exited unexpectedly:" >&2
      cat "$DIR/server.log" >&2 || true
      exit 1
    fi
    i=$((i + 1))
  done
fi

printf '%s\n' '{REMOTE_PROVISION_OK_MARKER}'
"#
    )
}

fn build_remove_remote_script(quic_port: u16) -> String {
    let systemd_helper = build_systemd_helper_snippet();
    let stop_snippet = build_stop_servers_snippet(quic_port);
    format!(
        r#"set -eu
BASE="${{QWP_REMOTE_CONFIG_DIR:-${{XDG_CONFIG_HOME:-$HOME/.config}}/quic-waypipe}}"
DIR="$BASE/server"
{systemd_helper}
detect_systemd_service
{stop_snippet}
stop_existing_servers
rm -rf "$DIR"
"#
    )
}

/// Manages paired remote devices, local & remote mTLS certificates, and installed `.desktop` entries.
#[derive(Debug, Clone)]
pub struct DeviceManager {
    config_dir: PathBuf,
    applications_dir: PathBuf,
    devices: Vec<RemoteDevice>,
}

impl DeviceManager {
    pub fn load_default() -> Result<Self> {
        Self::load_or_init(default_config_dir(), default_local_applications_dir())
    }

    pub fn load_or_init(config_dir: PathBuf, applications_dir: PathBuf) -> Result<Self> {
        create_private_dir_all(&config_dir).with_context(|| {
            format!(
                "failed to create config directory {}",
                config_dir.display()
            )
        })?;
        fs::create_dir_all(&applications_dir).with_context(|| {
            format!(
                "failed to create applications directory {}",
                applications_dir.display()
            )
        })?;

        let cfg_path = config_dir.join(CONFIG_FILENAME);
        let devices = if cfg_path.exists() {
            let raw = fs::read_to_string(&cfg_path)
                .with_context(|| format!("failed to read {}", cfg_path.display()))?;
            let parsed: DevicesConfigFile = serde_json::from_str(&raw)
                .with_context(|| format!("failed to parse {}", cfg_path.display()))?;
            parsed.devices
        } else {
            Vec::new()
        };

        Ok(Self {
            config_dir,
            applications_dir,
            devices,
        })
    }

    pub fn config_dir(&self) -> &Path {
        &self.config_dir
    }

    pub fn applications_dir(&self) -> &Path {
        &self.applications_dir
    }

    pub fn config_dir_override_for_desktop(&self) -> Option<&Path> {
        if self.config_dir != default_config_dir() {
            Some(&self.config_dir)
        } else {
            None
        }
    }

    pub fn devices(&self) -> &[RemoteDevice] {
        &self.devices
    }

    pub fn get_device(&self, device_id: &str) -> Option<&RemoteDevice> {
        self.devices.iter().find(|d| d.id == device_id)
    }

    pub fn get_device_mut(&mut self, device_id: &str) -> Option<&mut RemoteDevice> {
        self.devices.iter_mut().find(|d| d.id == device_id)
    }

    pub fn save(&self) -> Result<()> {
        create_private_dir_all(&self.config_dir)?;
        let cfg_path = self.config_dir.join(CONFIG_FILENAME);
        let tmp_path = self.config_dir.join(CONFIG_TMP_FILENAME);
        let data = DevicesConfigFile {
            devices: self.devices.clone(),
        };
        let json = serde_json::to_string_pretty(&data)
            .context("failed to serialize devices config")?;
        fs::write(&tmp_path, json)
            .with_context(|| format!("failed to write {}", tmp_path.display()))?;
        fs::rename(&tmp_path, &cfg_path)
            .with_context(|| format!("failed to persist {}", cfg_path.display()))?;
        Ok(())
    }

    /// Generate mTLS certificates locally, provision them onto the remote host via SSH,
    /// and start the remote `quic-waypipe-server` without mutating `config.json`.
    pub fn provision_new_device(
        config_dir: &Path,
        existing_ids: &[String],
        req: AddDeviceRequest,
        auth: &SshAuth,
    ) -> Result<RemoteDevice> {
        let host = req.host.trim().to_string();
        let ssh_user = req.ssh_user.trim().to_string();
        validate_ssh_host_and_user(&host, &ssh_user)?;

        let name = if req.name.trim().is_empty() {
            host.clone()
        } else {
            req.name.trim().to_string()
        };
        let device_id = allocate_device_id_from_existing(existing_ids, &name, &host);
        let mut id_components = Path::new(&device_id).components();
        if !matches!(
            (id_components.next(), id_components.next()),
            (Some(std::path::Component::Normal(_)), None)
        ) {
            bail!("invalid sanitized device ID '{device_id}'");
        }
        let server_name = req
            .server_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .unwrap_or_else(|| format!("quic-waypipe-{device_id}"));
        let remote_bin = req
            .remote_bin
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("quic-waypipe-server")
            .to_string();

        let cert_dir = config_dir.join("devices").join(&device_id);
        let certs = generate_keypair_files_with_sans(
            &cert_dir,
            &server_name,
            std::slice::from_ref(&host),
        )?;

        let server_cert_pem = fs::read_to_string(&certs.server_cert)?;
        let server_key_pem = fs::read_to_string(&certs.server_key)?;
        let client_cert_pem = fs::read_to_string(&certs.client_cert)?;

        let script = build_provision_remote_script(
            req.quic_port,
            &remote_bin,
            server_cert_pem.trim_end(),
            server_key_pem.trim_end(),
            client_cert_pem.trim_end(),
        );

        let stdout = match run_ssh_script(&host, req.ssh_port, &ssh_user, auth, &script) {
            Ok(out) => out,
            Err(err) => {
                let _ = fs::remove_dir_all(&cert_dir);
                return Err(err);
            }
        };
        if !stdout
            .lines()
            .any(|line| line.trim() == REMOTE_PROVISION_OK_MARKER)
        {
            let _ = fs::remove_dir_all(&cert_dir);
            bail!("remote provisioning did not confirm startup ({REMOTE_PROVISION_OK_MARKER})");
        }

        Ok(RemoteDevice {
            id: device_id,
            name,
            host,
            quic_port: req.quic_port,
            ssh_user,
            ssh_port: req.ssh_port,
            server_name,
            remote_bin,
            cert_dir,
            quic_options: DeviceQuicOptions::default(),
            installed_apps: HashMap::new(),
            cached_remote_apps: Vec::new(),
        })
    }

    /// Commit a provisioned `RemoteDevice` into the live `DeviceManager` and persist `config.json`.
    pub fn commit_added_device(&mut self, device: RemoteDevice) -> Result<RemoteDevice> {
        if self.devices.iter().any(|d| d.id == device.id) {
            bail!("device ID '{}' already exists", device.id);
        }
        self.devices.push(device.clone());
        self.save()?;
        Ok(device)
    }

    /// Generate mTLS certificates locally, provision them onto the remote host via SSH,
    /// start the remote `quic-waypipe-server`, and register the device locally.
    pub fn add_device(&mut self, req: AddDeviceRequest, auth: &SshAuth) -> Result<RemoteDevice> {
        let existing_ids: Vec<String> = self.devices.iter().map(|d| d.id.clone()).collect();
        let device = Self::provision_new_device(&self.config_dir, &existing_ids, req, auth)?;
        self.commit_added_device(device)
    }

    /// Start (or cleanly restart) the remote `quic-waypipe-server` over SSH for a device snapshot.
    pub fn start_remote_server_for_device(device: &RemoteDevice, auth: &SshAuth) -> Result<()> {
        let script = build_start_remote_server_script(
            device.quic_port,
            &device.remote_bin,
        );
        let stdout = run_ssh_script(
            &device.host,
            device.ssh_port,
            &device.ssh_user,
            auth,
            &script,
        )?;
        if !stdout
            .lines()
            .any(|line| line.trim() == REMOTE_PROVISION_OK_MARKER)
        {
            bail!("remote server start did not confirm startup ({REMOTE_PROVISION_OK_MARKER})");
        }
        Ok(())
    }

    /// Start (or cleanly restart) the remote `quic-waypipe-server` over SSH using existing
    /// provisioned mTLS certificates for `device_id`.
    pub fn start_remote_server(&self, device_id: &str, auth: &SshAuth) -> Result<()> {
        let device = self
            .get_device(device_id)
            .ok_or_else(|| anyhow!("unknown device '{device_id}'"))?;
        Self::start_remote_server_for_device(device, auth)
    }

    /// Re-issue fresh mTLS certificates on both remote host and local `device.cert_dir` without
    /// mutating `DeviceManager` / `config.json`.
    pub fn reissue_certificates_remote(
        config_dir: &Path,
        device: &RemoteDevice,
        auth: &SshAuth,
    ) -> Result<()> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let staging_dir = config_dir
            .join("tmp")
            .join(format!("reissue-{}-{nanos}", sanitize_id(&device.id)));
        let certs = generate_keypair_files_with_sans(
            &staging_dir,
            &device.server_name,
            std::slice::from_ref(&device.host),
        )?;

        let server_cert_pem = fs::read_to_string(&certs.server_cert)?;
        let server_key_pem = fs::read_to_string(&certs.server_key)?;
        let client_cert_pem = fs::read_to_string(&certs.client_cert)?;
        let client_key_pem = fs::read_to_string(&certs.client_key)?;

        let script = build_provision_remote_script(
            device.quic_port,
            &device.remote_bin,
            server_cert_pem.trim_end(),
            server_key_pem.trim_end(),
            client_cert_pem.trim_end(),
        );

        let ssh_res = run_ssh_script(
            &device.host,
            device.ssh_port,
            &device.ssh_user,
            auth,
            &script,
        );
        let stdout = match ssh_res {
            Ok(out) => out,
            Err(err) => {
                let _ = fs::remove_dir_all(&staging_dir);
                return Err(err);
            }
        };
        if !stdout
            .lines()
            .any(|line| line.trim() == REMOTE_PROVISION_OK_MARKER)
        {
            let _ = fs::remove_dir_all(&staging_dir);
            bail!(
                "remote certificate update did not confirm commit ({REMOTE_PROVISION_OK_MARKER}); local certificates unchanged"
            );
        }

        fs::create_dir_all(&device.cert_dir)?;
        write_atomic_file(&device.server_cert_path(), &server_cert_pem, false)?;
        write_atomic_file(&device.server_key_path(), &server_key_pem, true)?;
        write_atomic_file(&device.client_cert_path(), &client_cert_pem, false)?;
        write_atomic_file(&device.client_key_path(), &client_key_pem, true)?;
        let _ = fs::remove_dir_all(&staging_dir);
        Ok(())
    }

    /// Refresh local `.desktop` entries after certificate reissue using live `DeviceManager` state.
    pub fn finish_reissue_certificates(
        &mut self,
        device_id: &str,
        client_bin: &Path,
    ) -> Result<RemoteDevice> {
        self.regenerate_device_desktop_entries(device_id, client_bin)?;
        self.get_device(device_id)
            .cloned()
            .ok_or_else(|| anyhow!("device '{device_id}' missing after reissue"))
    }

    /// Re-issue fresh mTLS certificates on both client and server atomically, start/restart the
    /// remote server, and update local credentials and installed `.desktop` files only after the
    /// remote host confirms success.
    pub fn reissue_certificates(
        &mut self,
        device_id: &str,
        auth: &SshAuth,
        client_bin: &Path,
    ) -> Result<RemoteDevice> {
        let device = self
            .get_device(device_id)
            .cloned()
            .ok_or_else(|| anyhow!("unknown device '{device_id}'"))?;
        Self::reissue_certificates_remote(&self.config_dir, &device, auth)?;
        self.finish_reissue_certificates(device_id, client_bin)
    }

    /// Update per-device QUIC/`waypipe` startup options and optional remote binary path,
    /// persist `config.json`, and refresh `.desktop` entries.
    pub fn update_device_settings(
        &mut self,
        device_id: &str,
        quic_options: DeviceQuicOptions,
        remote_bin: Option<String>,
        client_bin: &Path,
    ) -> Result<RemoteDevice> {
        {
            let device = self
                .get_device_mut(device_id)
                .ok_or_else(|| anyhow!("unknown device '{device_id}'"))?;
            device.quic_options = quic_options;
            if let Some(bin) = remote_bin {
                let trimmed = bin.trim();
                if !trimmed.is_empty() {
                    device.remote_bin = trimmed.to_string();
                }
            }
        }
        self.save()?;
        self.regenerate_device_desktop_entries(device_id, client_bin)?;
        self.get_device(device_id)
            .cloned()
            .ok_or_else(|| anyhow!("device '{device_id}' missing after update"))
    }

    /// Update per-device QUIC/`waypipe` startup options, persist `config.json`, and refresh `.desktop` entries.
    pub fn update_device_options(
        &mut self,
        device_id: &str,
        quic_options: DeviceQuicOptions,
        client_bin: &Path,
    ) -> Result<RemoteDevice> {
        self.update_device_settings(device_id, quic_options, None, client_bin)
    }

    fn regenerate_device_desktop_entries(
        &mut self,
        device_id: &str,
        client_bin: &Path,
    ) -> Result<()> {
        let Some(device) = self.get_device(device_id).cloned() else {
            return Ok(());
        };
        if device.installed_apps.is_empty() {
            return Ok(());
        }
        let cfg_override = self.config_dir_override_for_desktop().map(Path::to_path_buf);
        for installed in device.installed_apps.values() {
            if let Some(app) = device
                .cached_remote_apps
                .iter()
                .find(|a| a.id == installed.app_id)
            {
                let icon_override = installed.icon_file.as_deref().filter(|p| p.is_file());
                let _ = install_local_desktop_entry_in_dir(
                    &self.applications_dir,
                    client_bin,
                    &device.id,
                    &device.name,
                    cfg_override.as_deref(),
                    icon_override,
                    app,
                    &installed.options,
                )?;
            }
        }
        Ok(())
    }

    /// Stop and remove remote server credentials for `device` via SSH without modifying local state.
    pub fn remove_remote_device_ssh(device: &RemoteDevice, auth: &SshAuth) -> Result<()> {
        let script = build_remove_remote_script(device.quic_port);
        run_ssh_script(
            &device.host,
            device.ssh_port,
            &device.ssh_user,
            auth,
            &script,
        )?;
        Ok(())
    }

    /// Remove all local `.desktop` entries, icons, certificates, and `config.json` entry for
    /// `device_id` on the live `DeviceManager`.
    pub fn commit_remove_local_device(&mut self, device_id: &str) -> Result<()> {
        let device = self
            .get_device(device_id)
            .cloned()
            .ok_or_else(|| anyhow!("unknown device '{device_id}'"))?;

        uninstall_all_device_desktop_entries_in_dir(&self.applications_dir, &device.id)?;
        for installed in device.installed_apps.values() {
            if let Some(ref icon_path) = installed.icon_file {
                if icon_path.exists() {
                    let _ = fs::remove_file(icon_path);
                }
            }
        }
        let other_ids: Vec<&str> = self
            .devices
            .iter()
            .filter(|d| d.id != device.id)
            .map(|d| d.id.as_str())
            .collect();
        uninstall_all_device_icons_excluding(&self.applications_dir, &device.id, &other_ids)?;

        if device.cert_dir.exists() {
            let _ = fs::remove_dir_all(&device.cert_dir);
        }
        self.devices.retain(|d| d.id != device_id);
        self.save()?;
        Ok(())
    }

    /// Remove a paired device: stop & remove remote server credentials via SSH (unless
    /// `force_local_only`), uninstall all local `.desktop` entries and cached icons for that
    /// device, and delete local certificates and device metadata.
    pub fn remove_device(
        &mut self,
        device_id: &str,
        auth: Option<&SshAuth>,
        force_local_only: bool,
    ) -> Result<()> {
        let device = self
            .get_device(device_id)
            .cloned()
            .ok_or_else(|| anyhow!("unknown device '{device_id}'"))?;

        if !force_local_only {
            let ssh_auth = auth.ok_or_else(|| {
                anyhow!("SSH authentication is required to decommission remote device '{device_id}'")
            })?;
            Self::remove_remote_device_ssh(&device, ssh_auth)?;
        }

        self.commit_remove_local_device(device_id)
    }

    pub fn set_cached_remote_apps(
        &mut self,
        device_id: &str,
        apps: Vec<RemoteDesktopApp>,
    ) -> Result<()> {
        let device = self
            .get_device_mut(device_id)
            .ok_or_else(|| anyhow!("unknown device '{device_id}'"))?;
        device.cached_remote_apps = apps;
        self.save()
    }

    /// Install a remote `.desktop` application locally (along with a fetched local icon if
    /// available) or update its per-app QUIC options when already installed.
    pub fn install_app(
        &mut self,
        device_id: &str,
        app: &RemoteDesktopApp,
        options: AppQuicOptions,
        client_bin: &Path,
        remote_icon: Option<&RemoteAppIcon>,
    ) -> Result<PathBuf> {
        let device = self
            .get_device(device_id)
            .cloned()
            .ok_or_else(|| anyhow!("unknown device '{device_id}'"))?;
        let icon_file = match remote_icon {
            Some(icon) => Some(install_local_app_icon(
                &self.applications_dir,
                &device.id,
                &app.id,
                icon,
            )?),
            None => device
                .installed_apps
                .get(&app.id)
                .and_then(|existing| existing.icon_file.clone())
                .filter(|p| p.is_file()),
        };

        let cfg_override = self.config_dir_override_for_desktop().map(Path::to_path_buf);
        let desktop_file = install_local_desktop_entry_in_dir(
            &self.applications_dir,
            client_bin,
            &device.id,
            &device.name,
            cfg_override.as_deref(),
            icon_file.as_deref(),
            app,
            &options,
        )?;

        let device_mut = self
            .get_device_mut(device_id)
            .ok_or_else(|| anyhow!("unknown device '{device_id}'"))?;
        device_mut.installed_apps.insert(
            app.id.clone(),
            InstalledAppConfig {
                app_id: app.id.clone(),
                app_name: app.name.clone(),
                desktop_file: desktop_file.clone(),
                icon_file,
                options,
            },
        );
        self.save()?;
        Ok(desktop_file)
    }

    /// Uninstall a locally installed `.desktop` launcher and its cached icon for the specified
    /// device and app.
    pub fn uninstall_app(&mut self, device_id: &str, app_id: &str) -> Result<()> {
        let _ = uninstall_local_desktop_entry_in_dir(&self.applications_dir, device_id, app_id)?;
        if let Some(device_mut) = self.get_device_mut(device_id) {
            if let Some(removed) = device_mut.installed_apps.remove(app_id) {
                if removed.desktop_file.exists() {
                    let _ = fs::remove_file(&removed.desktop_file);
                }
                if let Some(ref icon_path) = removed.icon_file {
                    if icon_path.exists() {
                        let _ = fs::remove_file(icon_path);
                    }
                }
            }
        }
        let _ = uninstall_local_app_icon(&self.applications_dir, device_id, app_id)?;
        self.save()?;
        Ok(())
    }
}

fn allocate_device_id_from_existing(existing_ids: &[String], name: &str, host: &str) -> String {
    let base_raw = if !name.trim().is_empty() {
        name.trim()
    } else {
        host.trim()
    };
    let base = sanitize_id(&base_raw.to_lowercase());
    if existing_ids.iter().all(|id| id != &base) {
        return base;
    }
    let mut idx = 2usize;
    loop {
        let cand = format!("{base}-{idx}");
        if existing_ids.iter().all(|id| id != &cand) {
            return cand;
        }
        idx += 1;
    }
}

fn write_atomic_file(path: &Path, contents: &str, private: bool) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("missing parent directory for {}", path.display()))?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| anyhow!("invalid filename for {}", path.display()))?;
    let tmp_path = parent.join(format!(".{name}.tmp"));
    fs::write(&tmp_path, contents)
        .with_context(|| format!("failed to write temporary file {}", tmp_path.display()))?;
    #[cfg(unix)]
    if private {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600))
            .with_context(|| format!("failed to set 0600 permissions on {}", tmp_path.display()))?;
    }
    fs::rename(&tmp_path, path)
        .with_context(|| format!("failed to atomically replace {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_validate_ssh_host_and_user_rejects_option_injection_and_whitespace() {
        assert!(validate_ssh_host_and_user("10.0.0.2", "alice").is_ok());
        assert!(validate_ssh_host_and_user("host.example.com", "user_1-a").is_ok());

        assert!(validate_ssh_host_and_user("-oProxyCommand=id", "alice").is_err());
        assert!(validate_ssh_host_and_user("10.0.0.2", "-oProxyCommand=id").is_err());
        assert!(validate_ssh_host_and_user("host with space", "alice").is_err());
        assert!(validate_ssh_host_and_user("10.0.0.2", "alice@evil").is_err());
        assert!(validate_ssh_host_and_user("", "alice").is_err());
        assert!(validate_ssh_host_and_user("10.0.0.2", "").is_err());
    }

    #[test]
    fn test_split_ssh_actions_preserve_concurrent_manager_edits() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::temp_dir().join(format!("qwp-h7-test-{}-{nanos}", std::process::id()));
        let cfg_dir = base.join("cfg");
        let apps_dir = base.join("apps");
        let mock_ssh = base.join("mock-ssh.sh");
        fs::create_dir_all(&base).unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            fs::write(
                &mock_ssh,
                format!("#!/bin/sh\ncat >/dev/null\nprintf '%s\\n' '{REMOTE_PROVISION_OK_MARKER}'\n"),
            )
            .unwrap();
            fs::set_permissions(&mock_ssh, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let auth = SshAuth {
            ssh_bin: mock_ssh,
            ..Default::default()
        };

        let mut mgr = DeviceManager::load_or_init(cfg_dir.clone(), apps_dir.clone()).unwrap();
        let dev1 = mgr
            .add_device(
                AddDeviceRequest {
                    name: "Box One".to_string(),
                    host: "10.0.0.1".to_string(),
                    quic_port: 4433,
                    ssh_user: "alice".to_string(),
                    ssh_port: 22,
                    server_name: None,
                    remote_bin: None,
                },
                &auth,
            )
            .unwrap();

        // Simulate ReissueCerts running on snapshot while user installs an app concurrently.
        let dev1_snapshot = mgr.get_device(&dev1.id).unwrap().clone();
        DeviceManager::reissue_certificates_remote(&cfg_dir, &dev1_snapshot, &auth).unwrap();

        let app = RemoteDesktopApp {
            id: "term.desktop".to_string(),
            name: "Terminal".to_string(),
            generic_name: None,
            comment: None,
            exec: "xterm".to_string(),
            command_args: vec!["xterm".to_string()],
            icon: None,
            categories: vec![],
            terminal: false,
            startup_wm_class: None,
        };
        mgr.install_app(
            &dev1.id,
            &app,
            AppQuicOptions::default(),
            Path::new("/usr/bin/quic-waypipe-client"),
            None,
        )
        .unwrap();

        // Completing reissue on live manager preserves the concurrently installed app.
        let updated = mgr
            .finish_reissue_certificates(&dev1.id, Path::new("/usr/bin/quic-waypipe-client"))
            .unwrap();
        assert!(updated.installed_apps.contains_key("term.desktop"));

        // Simulate AddDevice provisioning while user keeps editing dev1 concurrently.
        let existing_ids: Vec<String> = mgr.devices().iter().map(|d| d.id.clone()).collect();
        let dev2 = DeviceManager::provision_new_device(
            &cfg_dir,
            &existing_ids,
            AddDeviceRequest {
                name: "Box Two".to_string(),
                host: "10.0.0.2".to_string(),
                quic_port: 4434,
                ssh_user: "alice".to_string(),
                ssh_port: 22,
                server_name: None,
                remote_bin: None,
            },
            &auth,
        )
        .unwrap();
        mgr.set_cached_remote_apps(&dev1.id, vec![app]).unwrap();
        mgr.commit_added_device(dev2).unwrap();

        let reloaded = DeviceManager::load_or_init(cfg_dir, apps_dir).unwrap();
        assert_eq!(reloaded.devices().len(), 2);
        let d1 = reloaded.get_device(&dev1.id).unwrap();
        assert!(d1.installed_apps.contains_key("term.desktop"));
        assert_eq!(d1.cached_remote_apps.len(), 1);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_run_ssh_script_missing_ssh_and_broken_pipe_preserves_stderr() {
        let missing_auth = SshAuth {
            ssh_bin: PathBuf::from("/nonexistent/qwp-missing-ssh"),
            ..Default::default()
        };
        let err = run_ssh_script("127.0.0.1", 22, "alice", &missing_auth, "true").unwrap_err();
        assert!(
            err.to_string().contains("was not found in PATH"),
            "unexpected missing ssh error: {err:#}"
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let dir = std::env::temp_dir().join(format!("qwp-ssh-bp-{}-{nanos}", std::process::id()));
            fs::create_dir_all(&dir).unwrap();
            let mock_ssh = dir.join("mock-ssh-early-exit.sh");
            fs::write(
                &mock_ssh,
                "#!/bin/sh\necho 'Permission denied (publickey).' >&2\nexit 255\n",
            )
            .unwrap();
            fs::set_permissions(&mock_ssh, fs::Permissions::from_mode(0o755)).unwrap();

            // Write a large script (> 256 KiB) so stdin.write_all hits BrokenPipe immediately.
            let large_script = "# padding\n".repeat(40_000);
            let auth = SshAuth {
                ssh_bin: mock_ssh,
                ..Default::default()
            };
            let err = run_ssh_script("127.0.0.1", 22, "alice", &auth, &large_script).unwrap_err();
            let msg = format!("{err:#}");
            assert!(
                msg.contains("Permission denied (publickey)."),
                "expected ssh stderr to be preserved on BrokenPipe, got: {msg}"
            );

            let script = build_start_remote_server_script(4433, "/opt/non-exec-server");
            assert!(script.contains("remote quic-waypipe-server binary is not executable"));

            let _ = fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn test_run_ssh_script_uses_shortened_connect_timeout_args() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let dir = std::env::temp_dir().join(format!("qwp-ssh-args-{}-{nanos}", std::process::id()));
            fs::create_dir_all(&dir).unwrap();
            let mock_ssh = dir.join("mock-ssh-args.sh");
            fs::write(&mock_ssh, "#!/bin/sh\ncat >/dev/null\nprintf '%s\\n' \"$*\"\n").unwrap();
            fs::set_permissions(&mock_ssh, fs::Permissions::from_mode(0o755)).unwrap();

            let auth = SshAuth {
                ssh_bin: mock_ssh,
                ..Default::default()
            };
            let stdout = run_ssh_script("127.0.0.1", 22, "alice", &auth, "true").unwrap();
            assert!(
                stdout.contains("ConnectTimeout=5"),
                "expected ConnectTimeout=5 in ssh args, got: {stdout}"
            );
            assert!(
                stdout.contains("ServerAliveInterval=10"),
                "expected ServerAliveInterval=10 in ssh args, got: {stdout}"
            );
            assert!(
                stdout.contains("ServerAliveCountMax=3"),
                "expected ServerAliveCountMax=3 in ssh args, got: {stdout}"
            );

            let _ = fs::remove_dir_all(&dir);
        }
    }
}
