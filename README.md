# quic-waypipe

[日本語版はこちら (README.ja.md)](README.ja.md)

Forward remote Wayland and XWayland applications over **QUIC (UDP + mutual TLS)** using [`waypipe`](https://gitlab.freedesktop.org/mstoeckl/waypipe) as the Wayland protocol engine.

## Overview

`quic-waypipe` replaces SSH TCP tunneling with a low-latency, multi-stream QUIC transport layer for `waypipe`, along with integrated audio forwarding and a pure-Rust Iced desktop manager.

### Key Features

- **QUIC Transport & Mutual TLS (mTLS)**: Built on `quinn` and `rustls` (`aws-lc-rs`), supporting BBR / CUBIC congestion control and per-device pinned client/server certificates.
- **Multi-Stream Priority Scheduling (Phase 2 Bridge)**: Parses `waypipe` wire messages to separate ordered control/input messages from asynchronous bulk pipe transfers (`Lane 2 Bulk`), reducing head-of-line blocking (a `--single-stream` transparent mode is also available).
- **Network Profiles**: Built-in `lan`, `wan`, and `slow` presets configuring QUIC transport windows, ACK frequency, `waypipe` compression/video, and Opus audio defaults.
- **Audio Forwarding**:
  - `pulse`: PulseAudio / PipeWire Unix domain socket proxy.
  - `opus`: Low-latency 48 kHz stereo Opus audio over QUIC streams / datagrams, with optional microphone forwarding (`--audio-mic`), FEC, DTX, and an adaptive jitter buffer.
- **GPU / Video & XWayland Support**: Auto-detects `/dev/dri/renderD*` and Vulkan DMABUF support, supports `waypipe --video` encoding options, and forwards X11 apps via `waypipe --xwls` (`xwayland-satellite`).
- **Iced (Rust) Management GUI (`quic-waypipe-gui`)**: Registers remote hosts over SSH, generates and provisions mTLS certificates automatically, starts the remote server, browses remote `.desktop` applications, and installs local `.desktop` launchers (English / Japanese UI, Light / Dark / System theme).

### Architecture

```mermaid
flowchart LR
    subgraph Local["Local Client (Wayland)"]
        GUI["quic-waypipe-gui (Iced)"]
        Client["quic-waypipe-client"]
        WaypipeC["waypipe client"]
        AudioC["PulseAudio / PipeWire"]
        GUI -->|".desktop / launch"| Client
        Client <-->|UDS| WaypipeC
        Client <-->|"Pulse / Opus"| AudioC
    end

    Client <-->|"QUIC UDP :4433 (mTLS)"| Server

    subgraph Remote["Remote Server (Linux)"]
        Server["quic-waypipe-server"]
        WaypipeS["waypipe server"]
        App["Remote Wayland / X11 App"]
        AudioS["PulseAudio / PipeWire"]
        Server <-->|UDS| WaypipeS
        WaypipeS <-->|Wayland / XWayland| App
        Server <-->|"Pulse / Opus"| AudioS
    end
```

### Workspace Crates

| Crate | Type | Role |
| --- | --- | --- |
| `quic-waypipe-server` | Binary | QUIC relay server; accepts mTLS connections, probes bandwidth, spawns `waypipe server` per session, and scans remote `.desktop` apps |
| `quic-waypipe-client` | Binary | QUIC relay client; connects to the remote server, spawns local `waypipe client`, and launches remote commands |
| `quic-waypipe-gui` | Binary | Iced (Rust) GUI for device pairing, SSH mTLS certificate provisioning/reissue, server control, and local `.desktop` launcher management |
| `quic-waypipe-bench` | Binary | Native Wayland benchmark & diagnostic GUI for isolating DMABUF (`XR24`/`AR24`) vs `wl_shm`, compression/queue bottlenecks, and input latency |
| `quic-waypipe-core` | Library | Shared configuration, network profiles, QUIC/mTLS transport setup, control protocol, and RPC helpers |
| `quic-waypipe-relay` | Library | Phase 1/2 stream bridges, `waypipe` wire parser, telemetry sampler, stderr video-error monitor, Pulse/Opus audio pipelines, and GPU/Vulkan detection |

---

## Requirements

### Supported OS

- **Linux** (Wayland compositor session on the local client)

### Build-Time Requirements

- **Rust toolchain** (Edition 2021, `cargo`)
- **Build tools**: C compiler (`gcc` or `clang`), `cmake`, `pkg-config` (required by `aws-lc-sys` and `audiopus_sys`)
- **Native development libraries** (for `quic-waypipe-server` and `quic-waypipe-client`):
  - PulseAudio development files (`libpulse`)
  - Opus development files (`libopus`)

> [!NOTE]
> `quic-waypipe-gui` is built with pure-Rust Iced (`wgpu` + `tiny-skia` software fallback) and has no GTK 4 or external GUI toolkit development package dependencies.

<details>
<summary>Package installation examples by distribution</summary>

- **Debian / Ubuntu**:
  ```sh
  sudo apt install build-essential cmake pkg-config libpulse-dev libopus-dev
  ```
- **Fedora**:
  ```sh
  sudo dnf install gcc cmake pkgconf-pkg-config pulseaudio-libs-devel opus-devel
  ```
- **Arch Linux**:
  ```sh
  sudo pacman -S base-devel cmake pkgconf libpulse opus
  ```

</details>

### Runtime Requirements

- **Remote Server**:
  - `waypipe` (`0.11.x` recommended, built with `lz4`, `zstd`, `dmabuf`, and `video` support)
  - Open UDP port for QUIC (default: `4433/udp`)
  - OpenSSH server (when using `quic-waypipe-gui` for initial mTLS provisioning or remote server startup)
  - PulseAudio or PipeWire (`pipewire-pulse`) + `pactl` (when using audio forwarding)
  - `xwayland-satellite` (when forwarding X11 apps with XWayland support enabled)
  - Accessible `/dev/dri/renderD*` and Vulkan driver (when using GPU/DMABUF forwarding)
- **Local Client**:
  - Active Wayland compositor session
  - `waypipe` (version compatible with the remote server)
  - OpenSSH client (`ssh`, when provisioning devices via `quic-waypipe-gui`)
  - PulseAudio or PipeWire (`pipewire-pulse`) (when using audio forwarding)
  - Wayland / X11 display session (GPU rendering via Vulkan/OpenGL, or automatic `tiny-skia` software fallback for `quic-waypipe-gui`)

---

## Build & Install

Clone the repository and build with Cargo:

```sh
git clone <REPOSITORY_URL>
cd ag-quic-waypipe
```

### Build All Binaries

```sh
cargo build --release
```

### Build Individual Binaries

```sh
# Remote server only
cargo build --release -p quic-waypipe-server

# Local client only
cargo build --release -p quic-waypipe-client

# Management GUI
cargo build --release -p quic-waypipe-gui

# Benchmark & diagnostic GUI
cargo build --release -p quic-waypipe-bench
```

Compiled binaries are placed in `target/release/`:

- `target/release/quic-waypipe-server`
- `target/release/quic-waypipe-client`
- `target/release/quic-waypipe-gui`
- `target/release/quic-waypipe-bench`

To install them into `~/.local/bin/` (matching the sample systemd unit):

```sh
mkdir -p ~/.local/bin
install -m 755 target/release/quic-waypipe-server ~/.local/bin/   # on remote server
install -m 755 target/release/quic-waypipe-client ~/.local/bin/   # on local client
install -m 755 target/release/quic-waypipe-gui ~/.local/bin/      # on local client
```

> [!TIP]
> For performance profiling with symbols intact, build with `--profile profiling` and follow [contrib/profiling.md](contrib/profiling.md):
> ```sh
> cargo build --profile profiling -p quic-waypipe-server
> ```

---

## Usage

### Quick Start

`quic-waypipe-server` requires provisioned mTLS certificates (`server-cert.pem`, `server-key.pem`, and `client-cert.pem`) before it can start. The easiest way to set them up is via `quic-waypipe-gui`:

1. Install `waypipe` and the compiled binaries on both the remote server and the local client, and ensure UDP port `4433` (or your chosen port) is reachable on the server.
2. Launch `quic-waypipe-gui` on the local client and click **+** (`Add Remote Device`). Enter the server host, SSH credentials, QUIC port, and remote binary path.
   - `quic-waypipe-gui` generates an mTLS keypair locally and deploys the certificates over SSH to `~/.config/quic-waypipe/server/` on the remote host.
3. Click **Start Server (SSH)** in the GUI, or start `quic-waypipe-server` directly on the remote server.
4. Refresh the remote app list in the GUI to install `.desktop` launchers locally, or run apps directly from the terminal using `quic-waypipe-client`.

---

### `quic-waypipe-server`

Run on the remote host:

```sh
quic-waypipe-server --listen 0.0.0.0:4433
```

#### Server Options

| Option | Default | Description |
| --- | --- | --- |
| `--listen <LISTEN>` | `0.0.0.0:4433` | UDP socket address to listen on |
| `--config-dir <CONFIG_DIR>` | `$QWP_REMOTE_CONFIG_DIR` or `~/.config/quic-waypipe` | Configuration and server certificate directory (`<dir>/server/`) |
| `--waypipe-bin <WAYPIPE_BIN>` | `waypipe` | Path to the `waypipe` binary |
| `--socket-dir <SOCKET_DIR>` | `/tmp` | Directory for temporary server Unix domain sockets |
| `--worker-threads <WORKER_THREADS>` | `2` | Number of Tokio async worker threads (`1`–`16`) |
| `--log-level <LOG_LEVEL>` | `info` | Tracing log filter (`error`, `warn`, `info`, `debug`, `trace`) |
| `-h`, `--help` | — | Print help |
| `-V`, `--version` | — | Print version |

Environment variables:

- `QWP_REMOTE_CONFIG_DIR`: Overrides the default server configuration directory (`~/.config/quic-waypipe`) when `--config-dir` is omitted.
- `RUST_LOG`: Standard tracing filter override (e.g., `RUST_LOG=info,quic_waypipe_relay::bridge_v2=debug`).

#### Running as a systemd User Service

A sample user unit is provided at [contrib/systemd/quic-waypipe-server.service](contrib/systemd/quic-waypipe-server.service):

```sh
mkdir -p ~/.config/systemd/user
cp contrib/systemd/quic-waypipe-server.service ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now quic-waypipe-server.service

# Optional: start automatically at boot before login
loginctl enable-linger "$USER"
```

---

### `quic-waypipe-client`

Run on the local Wayland client, specifying a paired device ID or display name from `config.json` and the remote command after `--`:

```sh
# Recommended for WAN: wan profile + Opus audio
quic-waypipe-client --device myserver --profile wan --audio opus -- firefox

# Forward microphone input as well with a 64 kbps Opus target bitrate
quic-waypipe-client --device myserver --profile wan --audio opus --audio-mic --audio-bitrate-kbps 64 -- firefox

# Low-latency uncompressed mode for LAN / VM-to-host
quic-waypipe-client --device myserver --profile lan -- foot

# Explicit video encoding override (for opaque XR24/XRGB8888 producers)
quic-waypipe-client --device myserver --profile wan --video h264,hwenc,swdec,bpf=350000 -- mpv --vo=gpu video.mp4
```

#### Network Profiles

| Preset | Congestion Control | Default `waypipe` Compression | Default `--video` | Bulk Threshold | Audio Defaults (when `--audio opus`) |
| --- | --- | --- | --- | --- | --- |
| `lan` | `bbr` | `lz4` | `h264,hw,bpf=400000` | `512` KiB | `128` kbps, FEC `0%`, DTX off |
| `wan` | `bbr` | `lz4` | `h264,hw,bpf=250000` | `256` KiB | `96` kbps, FEC `2%`, DTX off |
| `slow` | `bbr` | `zstd=3` | `h264,sw,bpf=100000` | `48` KiB | `36` kbps, FEC `15%`, DTX on |

> [!NOTE]
> When `--profile` is omitted on the CLI and not configured on the device, `quic-waypipe-client` falls back to a `wan`-like legacy baseline with video encoding disabled (`video = none`).

#### Client Options

| Option | Default | Description |
| --- | --- | --- |
| `--device <DEVICE>` | *(required)* | Paired device ID or display name in `config.json` |
| `--connect <CONNECT>` | Device config | Override remote `quic-waypipe-server` UDP address |
| `--config-dir <CONFIG_DIR>` | `~/.config/quic-waypipe` | Override local config and certificate directory |
| `--waypipe-bin <WAYPIPE_BIN>` | `waypipe` | Path to the local `waypipe` binary |
| `--socket-dir <SOCKET_DIR>` | `/tmp` | Directory for temporary client Unix domain sockets |
| `--profile <PROFILE>` | Device config | Network profile preset (`lan`, `wan`, `slow`) |
| `--compress <COMPRESS>` | From profile | Override `waypipe` compression (e.g., `none`, `zstd=1`, `lz4`, `zstd=5`) |
| `--video <VIDEO>` | From profile | Override `waypipe --video` options (e.g., `none`, `h264,hw,bpf=250000`) |
| `--gpu` / `--no-gpu` | Device config | Force-enable GPU auto-detection or force `waypipe --no-gpu` |
| `--threads <THREADS>` | From profile | Override `waypipe --threads` worker count |
| `--display <DISPLAY>` | Auto | Optional Wayland display name created on the remote server |
| `--single-stream` / `--multi-stream` | Device config | Select Phase 1 single-stream bridge or Phase 2 multi-stream bridge |
| `--bulk-threshold-kb <KB>` | From profile | Override Lane 2 bulk offload threshold in KiB |
| `--audio <AUDIO>` | `none` | Audio forwarding mode: `none`, `pulse`, or `opus` |
| `--audio-mic` | `false` | Forward microphone input (`Client -> Server`) with `--audio opus` |
| `--audio-bitrate-kbps <KBPS>` | From profile | Target Opus bitrate in kbps when using `--audio opus` |
| `--xwayland` / `--no-xwayland` | Device config (`true`) | Enable or disable X11 app forwarding via `waypipe --xwls` |
| `--congestion <CONGESTION>` | From profile | Override QUIC congestion control (`bbr` or `cubic`) |
| `--waypipe-debug` | `false` | Pass `-d` to both local and remote `waypipe` processes |
| `--log-level <LOG_LEVEL>` | `info` | Tracing log filter (`error`, `warn`, `info`, `debug`, `trace`) |
| `-h`, `--help` | — | Print help |
| `-V`, `--version` | — | Print version |

---

### `quic-waypipe-gui`

Launch the Iced desktop manager:

```sh
quic-waypipe-gui
```

#### GUI Options

| Option | Default | Description |
| --- | --- | --- |
| `--config-dir <CONFIG_DIR>` | `~/.config/quic-waypipe` | Override local config and certificate directory |
| `--applications-dir <APPLICATIONS_DIR>` | `~/.local/share/applications` | Override local `.desktop` installation directory |
| `--client-bin <CLIENT_BIN>` | Auto-detected | Override path to `quic-waypipe-client` used in `.desktop` launchers and test launches |
| `--log-level <LOG_LEVEL>` | `info` | Tracing log filter (`error`, `warn`, `info`, `debug`, `trace`) |
| `-h`, `--help` | — | Print help |
| `-V`, `--version` | — | Print version |

#### GUI Capabilities

- **Device Management**: Add/remove remote devices via SSH (key/agent or password via `SSH_ASKPASS`), start the remote server over SSH, reissue mTLS certificates, and edit per-device QUIC options (network profile, `--bulk-threshold-kb`, single/multi-stream) and app defaults (compression, video, GPU, threads, XWayland, audio).
- **Remote Application Browser**: Fetch and search `.desktop` entries installed on the remote server (with icons), filter installed apps, and test-launch directly.
- **Desktop Integration**: Install/uninstall local `.desktop` entries with per-app `waypipe` and audio overrides (`--compress`, `--video`, `--gpu`/`--no-gpu`, `--threads`, `--xwayland`/`--no-xwayland`, `--audio`, `--audio-mic`/`--no-audio-mic`, `--audio-bitrate-kbps`).

---

### `quic-waypipe-bench`

Dedicated native Wayland benchmark & diagnostic tool (`--mode dmabuf-xr24 | dmabuf-ar24 | shm`, `--pattern plasma | entropy | partial`, resolution presets `800x600` / `1280x720` / `1920x1080`, 60-step sweep bar, app-side timing HUD, input echo test, and `--duration` / `--json-stats` regression flags).

```sh
quic-waypipe-client --device <device> -- quic-waypipe-bench --mode dmabuf-xr24 --pattern plasma
```

See [contrib/profiling.md](contrib/profiling.md) for the full diagnostic workflow and hotkey reference.

---

### Configuration & Certificate Paths

- **Local Client**:
  - Device & app configuration: `~/.config/quic-waypipe/config.json` (respects `XDG_CONFIG_HOME`)
  - Per-device mTLS certificates: `~/.config/quic-waypipe/devices/<device-id>/{client-cert.pem,client-key.pem,server-cert.pem}`
  - Installed `.desktop` launchers: `~/.local/share/applications/quic-waypipe-*.desktop` (respects `XDG_DATA_HOME`)
- **Remote Server**:
  - Server mTLS certificates: `~/.config/quic-waypipe/server/{server-cert.pem,server-key.pem,client-cert.pem}` (respects `QWP_REMOTE_CONFIG_DIR` or `XDG_CONFIG_HOME`)

---

## License

This project is licensed under the [MIT License](LICENSE).
