# Profiling procedure and the io_uring decision record

## Decision record: not adopting io_uring (2026-11-21)

**Conclusion: we will not adopt io_uring for now.**

Assumed operating conditions:
- Separate physical machines connected over WAN / internet (tens to a few hundred Mbps, RTT ≥ 10 ms)
- Both server and client are desktop/laptop-class x86 machines with CPU headroom

Reasons:
1. At a few hundred Mbps the line bandwidth, RTT, and congestion control hit their limits before the CPU does. Cutting syscalls does not change throughput or latency (perceived responsiveness).
2. quinn's UDP I/O (`quinn-udp`) already batches with GSO/GRO and `sendmmsg`/`recvmmsg`, so there is little left for io_uring to gain.
3. Adopting it means moving off tokio to compio/monoio (compio-quic) or similar, which requires rewriting relay/server/client. That cost is high.
4. io_uring is often disabled in some environments (`kernel.io_uring_disabled`, containers, some distros).

### When to revisit (reconsider if any of these hold)
- In the perf profile below, **syscalls** (`__sys_sendmsg` / `__sys_recvmsg` / `sendmmsg` / `recvmmsg` / `unix_stream_*`, `epoll_wait`) take **≥ 25% of total CPU**, **and**
- The relay process **saturates one core (≥ 90%)** while the line has spare bandwidth
- Or the target environment changes (10GbE or faster LAN, low-power devices, many concurrent sessions on one server)

## 1. Build (with symbols)

`release` uses `strip = true`, so use the dedicated profile for profiling.

```sh
cargo build --profile profiling -p quic-waypipe-server
cargo build --profile profiling -p quic-waypipe-client
# Binaries: target/profiling/quic-waypipe-{server,client}
```

## 2. Load scenarios

Run each scenario for about 30 seconds, measuring the server (remote) and client (local) separately.

| Scenario | What to do | What to look at |
|---|---|---|
| A. Idle | Just launch firefox and leave it alone | Baseline (wakeups from keep-alive and telemetry) |
| B. Scrolling | Keep scrolling a long page | Latency and CPU for small to medium frames |
| C. Video | Full-screen video playback (with/without `--video`) | Throughput and the Lane2 Bulk path |

## 3. Telemetry (check whether the line is the bottleneck)

```sh
RUST_LOG=info,quic_waypipe_server=debug,quic_waypipe_relay::bridge_v2=debug \
  target/profiling/quic-waypipe-server --listen 0.0.0.0:4433
```

- `server QUIC telemetry metrics` (`server.rs`): `rtt_ms` / `queuing_delay_ms` / `tx_mbps` / `cwnd_kb`
  - If `tx_mbps` is pinned near line bandwidth → **line-bound** (CPU optimization, including io_uring, is pointless)
- `Phase 2 Option A bridge channel completed` (`bridge_v2.rs`): per-lane packet counts and `barrier_waits`
  - If `barrier_waits` is high → ordering waits between lanes are the problem (scheduler design, unrelated to I/O)

## 4. CPU usage (check whether the CPU is the bottleneck)

```sh
pidstat -u -t -p "$(pgrep -f quic-waypipe-server)" 1
```

- If no thread stays at ≥ 90% → **not CPU-bound**. Stop here.

## 5. perf / flamegraph (find what is using the CPU)

```sh
# Recording (requires kernel.perf_event_paranoid <= 1)
perf record -F 999 -g --call-graph dwarf -p "$(pgrep -f quic-waypipe-server)" -- sleep 30

# Breakdown summary
perf report --no-children --sort dso,symbol | head -50

# flamegraph (cargo install inferno)
perf script | inferno-collapse-perf | inferno-flamegraph > flame-server.svg
```

### How to read it

| Dominant frames | Meaning | Next step |
|---|---|---|
| `aws_lc_*` / `aes_gcm*` / `chacha*` | Encryption | Normal. Check that AES-NI is in use |
| `memcpy` / `__memmove_*` | Copies | Review slab / `Bytes` copies in `bridge_v2.rs` |
| `lz4*` / `zstd*` (inside waypipe) | Compression | Tune `--compress`, waypipe-side issue |
| `quinn_proto::*` | QUIC processing (ACKs, congestion control) | Tune ACK frequency and `send_window` |
| `__sys_sendmsg` / `udp_*` / `unix_stream_*` / `epoll_wait` | **Syscalls** | **Check the io_uring revisit criteria** |

## 6. Recording template

```
Date / commit:
Line (bandwidth, RTT):
Scenario:
  Peak eff_bw_mbps / rtt_ms / loss_pct:
  Relay process CPU% (max thread):
  perf top 5 (dso:symbol, %):
  Syscall share total:
Verdict: line-bound / CPU (crypto) / CPU (copies) / CPU (syscalls)
```

## 7. Emulating WAN links in Host ↔ VM setups

### Bidirectional `tc` shaping (do not shape only VM egress!)

A root qdisc on a VM interface (`ens3` / `enp1s0`) only shapes **egress** (VM → Host: input events and QUIC ACKs). Display frames flow **Host → VM**, so shaping only inside the VM adds RTT via delayed ACKs without actually capping downlink bandwidth.

Shape **both** directions with a split delay (e.g. `20ms ± 2.5ms` per direction = `40ms ± 5ms` RTT) and a TBF burst of at least `256kbit` (32 KiB) so QUIC GSO bursts are not artificially dropped by an 8 KiB bucket:

```sh
# Option A: Host tap/vnet egress (Host -> VM downlink) + VM NIC egress (VM -> Host uplink)
# On Host (replace vnet0 with the VM's tap device from `ip link` / `virsh domiflist`):
sudo tc qdisc add dev vnet0 root handle 1: tbf rate 50mbit burst 256kbit latency 50ms
sudo tc qdisc add dev vnet0 parent 1:1 handle 10: netem delay 20ms 2.5ms distribution normal

# On VM (replace ens3 / enp1s0 with the VM NIC):
sudo tc qdisc add dev ens3 root handle 1: tbf rate 50mbit burst 256kbit latency 50ms
sudo tc qdisc add dev ens3 parent 1:1 handle 10: netem delay 20ms 2.5ms distribution normal

# Option B: VM-only bidirectional shaping via IFB (if you prefer configuring only inside the VM)
sudo modprobe ifb numifbs=1
sudo ip link set dev ifb0 up
sudo tc qdisc add dev ens3 handle ffff: ingress
sudo tc filter add dev ens3 parent ffff: protocol ip u32 match u32 0 0 action mirred egress redirect dev ifb0
sudo tc qdisc add dev ifb0 root handle 1: tbf rate 50mbit burst 256kbit latency 50ms
sudo tc qdisc add dev ifb0 parent 1:1 handle 10: netem delay 20ms 2.5ms distribution normal
```

### Diagnosing `--video` fallbacks and Wayland RTT frame-pacing

Run the server with debug bridge/server logging:

```sh
RUST_LOG=info,quic_waypipe_relay::bridge_v2=debug,quic_waypipe_server=debug \
  quic-waypipe-server --listen 0.0.0.0:4433
```

1. **Verify startup options** in `spawned single waypipe server for session`: check `compress`, `video`, `no_gpu`, `threads`, `send_window_kb`, `recv_window_kb`.
2. **Verify whether `--video` is actually encoding** in `bridge_v2 throughput & latency diag`:
   - `vid_mbps > 0` (`vid_pkts > 0`) means `waypipe` is sending H.264/VP9/AV1 video packets.
   - `vid_mbps = 0.00` with high `buf_mbps` (and `waypipe --video is configured, but 0 video packets were sent...` warning) means `waypipe` fell back to raw/compressed `BufferFill`/`BufferDiff`.
   - Note: `waypipe 0.11.x` only video-encodes **opaque** DMABUF formats (`XR24`/`XRGB8888`, `XB24`, etc.). Applications such as Firefox that allocate **alpha** DMABUFs (`AR24`/`ARGB8888`) always fall back to `BufferDiff`; use `--compress zstd=1` (instead of `lz4`) on 50 Mbps WAN links for `AR24` apps, or test `--video` with an opaque `XR24` producer (`mpv --vo=gpu`, `vkcube`, or a nested compositor such as `cage -- firefox`).
   - On 50 Mbps WAN links with VM software decode, prefer `--video h264,hwenc,swdec,bpf=350000` (21 Mbps @ 60 fps) rather than `bpf=800000` (48 Mbps @ 60 fps) to leave headroom for audio and QUIC retransmissions.
3. **Wayland `wl_surface.frame` RTT lockstep**: Applications synchronized to `wl_surface.frame` (`wl_callback.done`) wait roughly 1 RTT per commit (~50 ms at 40 ms RTT on a 60 Hz display ≈ 20 FPS ceiling). To isolate this in Firefox during benchmarking, test `widget.wayland.vsync.enabled = false` in `about:config` (and `vblank_mode=0` for Mesa OpenGL if applicable).

## 8. Benchmarking & isolation with `quic-waypipe-bench`

`quic-waypipe-bench` is a native Wayland diagnostic GUI that isolates buffer format / GPU vs CPU paths, workload entropy, and `wl_surface.frame` pacing without toolkit heuristics (`iced` / `wgpu` / GTK forcing alpha formats).

### Build

```sh
cargo build --release -p quic-waypipe-bench
# Binary: target/release/quic-waypipe-bench
```

### Isolating environment vs application behavior

Run `quic-waypipe-server` with debug bridge logging and launch `quic-waypipe-bench` over `quic-waypipe-client`:

```sh
quic-waypipe-client --device <device> --video h264,hwenc,swdec,bpf=350000 -- \
  quic-waypipe-bench --mode dmabuf-xr24 --pattern plasma --resolution 1280x720
```

| Mode / Hotkey | Wayland Buffer Path | Expected `bridge_v2` Behavior | Purpose |
| --- | --- | --- | --- |
| `1` (`--mode dmabuf-xr24`) | DMABUF `XR24` (`XRGB8888`, `opaque_region` set) | `vid_mbps > 0` (`vid_pkts > 0`) | Baseline where `waypipe --video` HW encoding must activate |
| `2` (`--mode dmabuf-ar24`) | DMABUF `AR24` (`ARGB8888`, no `opaque_region`) | `vid_mbps = 0.00`, `buf_mbps` rises (`BufferDiff`) | Reproduces browser alpha-DMABUF fallback load & latency |
| `3` (`--mode shm`) | `wl_shm` CPU shared memory | `vid_mbps = 0.00`, `buf_mbps` (`lz4`/`zstd`) | Isolates pure CPU compression + QUIC transport throughput |

### Workload patterns, pacing & HUD hotkeys

- **Patterns**: `Q` (`plasma`, full-screen smooth change), `W` (`entropy`, PRNG noise + moving 2px checkerboard), `E` (`partial`, ~15% scrolling strip with exact `damage_buffer`).
- **Resolution presets**: `F1` (`800x600`), `F2` (`1280x720`), `F3` (`1920x1080`), or `R` to cycle.
- **Pacing**: `V` toggles between `FIXED` (`--fps 60` default, exposes queue saturation) and `FRAME_CB` (`wl_surface.frame` lockstep). `+`/`-` adjusts target FPS, `P` pauses, `0` resets counters.
- **Visual HUD & Input Echo**: Watch the 60-step sweep bar (frame cursor vs cyan wall-clock marker), large `#frame` + elapsed ms, app-side `DRAW/UPL/CMT/WAIT_REL/FCB` timings, and press `Space` (or click canvas) during heavy load to verify input-stream priority isolation.

### Automated regression runs

```sh
quic-waypipe-client --device <device> -- \
  quic-waypipe-bench --mode dmabuf-xr24 --pattern plasma --resolution 1280x720 --duration 15 --json-stats
```
