use std::collections::VecDeque;
use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use bytes::{BufMut, Bytes, BytesMut};
use libpulse_binding::def::BufferAttr;
use libpulse_binding::sample::{Format, Spec};
use libpulse_binding::stream::Direction;
use libpulse_simple_binding::Simple;
use quinn::{Connection, RecvStream, SendStream};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, watch, Notify};
use tracing::{debug, warn};

use quic_waypipe_core::config::APP_NAME;
pub use quic_waypipe_core::constants::AUDIO_STREAM_PRIORITY;

use crate::bridge_v1::bridge_uds_and_quic_v1_with_priority;
use crate::wire::read_exact_or_eof;

/// Channel mode prefix byte for Audio Method A (PulseAudio/PipeWire UDS proxy).
pub const MODE_AUDIO_PULSE: u8 = 0x03;

/// Channel mode prefix byte for Audio Method B (Opus real-time compressed stream).
pub const MODE_AUDIO_OPUS: u8 = 0x04;

/// Channel mode prefix byte for Audio Method B over QUIC Unreliable Datagrams (RFC 9221).
pub const MODE_AUDIO_OPUS_DGRAM: u8 = 0x05;

/// Datagram direction tag for Server -> Client speaker playback.
pub const OPUS_DGRAM_DIR_SPEAKER: u8 = 0x01;

/// Datagram direction tag for Client -> Server microphone capture.
pub const OPUS_DGRAM_DIR_MIC: u8 = 0x02;

/// Fixed header length (`[dir: u8][seq: u64 LE]`) prepended to each Opus QUIC datagram.
pub const OPUS_DGRAM_HDR_LEN: usize = 9;

/// Opus & PCM sample rate (48 kHz standard across Opus and PipeWire/PulseAudio).
pub const OPUS_SAMPLE_RATE: u32 = 48_000;

/// Stereo channel count.
pub const OPUS_CHANNELS: usize = 2;

/// 10 ms Opus frame size per channel at 48 kHz (480 samples/ch = 960 interleaved i16 samples).
pub const OPUS_FRAME_SAMPLES_PER_CH: usize = 480;

/// Interleaved PCM i16 samples per 10 ms stereo frame.
pub const OPUS_FRAME_PCM_SAMPLES: usize = OPUS_FRAME_SAMPLES_PER_CH * OPUS_CHANNELS;

/// Raw PCM byte size per 10 ms stereo S16LE frame (960 * 2 = 1920 bytes).
pub const OPUS_FRAME_BYTES: usize = OPUS_FRAME_PCM_SAMPLES * std::mem::size_of::<i16>();

/// Maximum encoded Opus packet buffer size in bytes.
pub const MAX_OPUS_PACKET_BYTES: usize = 4096;

/// Upper bound of consecutive missing frames synthesized via Opus PLC per packet gap.
const MAX_PLC_GAP_FRAMES: u64 = 5;

/// Bounded queue capacities across the Opus pipeline (keeps end-to-end audio latency low).
const OPUS_CAPTURE_QUEUE_CAP: usize = 8;
const OPUS_ENC_QUEUE_CAP: usize = 12;
const OPUS_ENC_DGRAM_QUEUE_CAP: usize = 8;
const OPUS_DEC_QUEUE_CAP: usize = 12;
const OPUS_DEC_DGRAM_QUEUE_CAP: usize = 10;
const OPUS_PLAYBACK_QUEUE_CAP: usize = 20;

/// Adaptive playout jitter-buffer and micro clock-drift compensation tuning for 10 ms PCM frames.
const PLAYBACK_PREFILL_FRAMES: usize = 4;
const PLAYBACK_LOW_WATER_FRAMES: usize = 1;
const PLAYBACK_RELEASE_LOW_FRAMES: usize = 3;
const PLAYBACK_HIGH_WATER_FRAMES: usize = 7;
const PLAYBACK_RELEASE_HIGH_FRAMES: usize = 5;
const PLAYBACK_OVERFLOW_DROP_FRAMES: usize = 14;
const PLAYBACK_DRIFT_HYSTERESIS_FRAMES: u32 = 20;
const PLAYBACK_UNDERRUN_WAIT_THRESHOLD: Duration = Duration::from_millis(45);
const PLAYBACK_CROSSFADE_SAMPLES_PER_CH: usize = 64;
const PLAYBACK_FADE_IN_SAMPLES_PER_CH: usize = 96;
const PLAYBACK_DIAG_INTERVAL: Duration = Duration::from_secs(5);

/// Discover the local PulseAudio / PipeWire native Unix socket path.
pub fn discover_local_pulse_socket(override_path: Option<&Path>) -> Result<PathBuf> {
    if let Some(p) = override_path {
        return Ok(p.to_path_buf());
    }

    if let Ok(pulse_server) = std::env::var("PULSE_SERVER") {
        let trimmed = pulse_server.trim();
        if !trimmed.is_empty() {
            let candidate = trimmed.strip_prefix("unix:").unwrap_or(trimmed);
            if candidate.starts_with('/') {
                return Ok(PathBuf::from(candidate));
            }
            bail!("unsupported non-unix PULSE_SERVER value: {pulse_server}");
        }
    }

    if let Ok(runtime_dir) = std::env::var("XDG_RUNTIME_DIR") {
        if !runtime_dir.is_empty() {
            return Ok(PathBuf::from(runtime_dir).join("pulse/native"));
        }
    }

    let uid = std::fs::metadata("/proc/self")
        .context("failed querying current UID via /proc/self")?
        .uid();
    Ok(PathBuf::from(format!("/run/user/{uid}/pulse/native")))
}

/// Read the local PulseAudio authentication cookie (typically 256 bytes) if available.
pub fn read_local_pulse_cookie(override_cookie: Option<&[u8]>) -> Option<Vec<u8>> {
    if let Some(cookie) = override_cookie {
        return Some(cookie.to_vec());
    }

    let mut candidates = Vec::new();
    if let Ok(p) = std::env::var("PULSE_COOKIE") {
        if !p.is_empty() {
            candidates.push(PathBuf::from(p));
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        if !home.is_empty() {
            let home_path = PathBuf::from(home);
            candidates.push(home_path.join(".config/pulse/cookie"));
            candidates.push(home_path.join(".pulse-cookie"));
        }
    }

    for path in candidates {
        if let Ok(bytes) = std::fs::read(&path) {
            if !bytes.is_empty() {
                debug!(path = %path.display(), len = bytes.len(), "loaded PulseAudio cookie");
                return Some(bytes);
            }
        }
    }
    None
}

/// Server-side Unix listener and cookie file for Audio Method A (`--audio pulse`).
pub struct ServerPulseProxy {
    pub sock_path: PathBuf,
    pub cookie_path: Option<PathBuf>,
    pub listener: UnixListener,
}

impl ServerPulseProxy {
    pub fn new(socket_dir: &Path, session_id: &str, pulse_cookie: Option<&[u8]>) -> Result<Self> {
        let sock_path = socket_dir.join(format!("qwp-pulse-{session_id}.sock"));
        let _ = std::fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path).with_context(|| {
            format!(
                "failed to bind server PulseAudio proxy socket at {}",
                sock_path.display()
            )
        })?;
        let _ = std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o600));

        let cookie_path = if let Some(cookie) = pulse_cookie.filter(|c| !c.is_empty()) {
            let path = socket_dir.join(format!("qwp-pulse-{session_id}.cookie"));
            let _ = std::fs::remove_file(&path);
            let mut file = OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .open(&path)
                .with_context(|| {
                    format!(
                        "failed to create PulseAudio cookie file at {}",
                        path.display()
                    )
                })?;
            file.write_all(cookie)
                .context("failed to write PulseAudio cookie")?;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
                .context("failed setting permissions on PulseAudio cookie")?;
            Some(path)
        } else {
            None
        };

        Ok(Self {
            sock_path,
            cookie_path,
            listener,
        })
    }

    pub fn pulse_server_env(&self) -> String {
        format!("unix:{}", self.sock_path.display())
    }
}

impl Drop for ServerPulseProxy {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.sock_path);
        if let Some(ref cookie_path) = self.cookie_path {
            let _ = std::fs::remove_file(cookie_path);
        }
    }
}

/// Write the 9-byte Audio Method A header (`[0x03][channel_id: u64 LE]`).
pub async fn write_audio_pulse_header(send: &mut SendStream, channel_id: u64) -> Result<()> {
    let _ = send.set_priority(AUDIO_STREAM_PRIORITY);
    let mut buf = [0u8; 9];
    buf[0] = MODE_AUDIO_PULSE;
    buf[1..9].copy_from_slice(&channel_id.to_le_bytes());
    send.write_all(&buf)
        .await
        .context("failed to write Audio Method A channel header")?;
    Ok(())
}

/// Bridge one PulseAudio UDS connection transparently over a QUIC stream at audio priority.
pub async fn bridge_audio_pulse_stream(
    uds: UnixStream,
    send: SendStream,
    recv: RecvStream,
) -> Result<()> {
    bridge_uds_and_quic_v1_with_priority(uds, send, recv, AUDIO_STREAM_PRIORITY).await
}

/// Dynamic runtime parameters applied live to an active Opus encoder without recreating streams.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpusRuntimeControl {
    pub bitrate_kbps: u32,
    pub packet_loss_perc: i32,
    pub dtx: bool,
}

impl Default for OpusRuntimeControl {
    fn default() -> Self {
        Self {
            bitrate_kbps: 96,
            packet_loss_perc: 0,
            dtx: false,
        }
    }
}

/// Stateful Opus encoder wrapper configured for 48 kHz stereo low-delay or VoIP mode.
pub struct OpusEncoderState {
    inner: opus::Encoder,
}

impl OpusEncoderState {
    pub fn new(bitrate_kbps: u32, voip_mode: bool) -> Result<Self> {
        let app = if voip_mode {
            opus::Application::Voip
        } else {
            opus::Application::LowDelay
        };
        let mut inner = opus::Encoder::new(OPUS_SAMPLE_RATE, opus::Channels::Stereo, app)
            .context("failed to create Opus encoder")?;
        let bps = (bitrate_kbps.clamp(16, 512) * 1000) as i32;
        inner
            .set_bitrate(opus::Bitrate::Bits(bps))
            .context("failed to configure Opus bitrate")?;
        inner
            .set_inband_fec(true)
            .context("failed to enable Opus inband FEC")?;
        Ok(Self { inner })
    }

    /// Apply live bitrate, expected packet-loss percentage (for FEC tuning), and DTX updates.
    pub fn apply_runtime_control(&mut self, ctrl: OpusRuntimeControl) -> Result<()> {
        let bps = (ctrl.bitrate_kbps.clamp(16, 512) * 1000) as i32;
        self.inner
            .set_bitrate(opus::Bitrate::Bits(bps))
            .context("failed updating live Opus bitrate")?;
        self.inner
            .set_packet_loss_perc(ctrl.packet_loss_perc.clamp(0, 100))
            .context("failed updating live Opus packet loss perc")?;
        self.inner
            .set_dtx(ctrl.dtx)
            .context("failed updating live Opus DTX")?;
        Ok(())
    }

    pub fn encode_frame(&mut self, pcm: &[i16]) -> Result<Vec<u8>> {
        let mut out = vec![0u8; MAX_OPUS_PACKET_BYTES];
        let encoded_len = self.encode_frame_into(pcm, &mut out)?;
        out.truncate(encoded_len);
        Ok(out)
    }

    pub fn encode_frame_into(&mut self, pcm: &[i16], out: &mut [u8]) -> Result<usize> {
        if pcm.len() != OPUS_FRAME_PCM_SAMPLES {
            bail!(
                "expected {OPUS_FRAME_PCM_SAMPLES} PCM samples per 10ms stereo frame, got {}",
                pcm.len()
            );
        }
        self.inner
            .encode(pcm, out)
            .context("Opus frame encoding failed")
    }
}

/// Stateful Opus decoder wrapper supporting normal packet decode and PLC (`packet == None`).
pub struct OpusDecoderState {
    inner: opus::Decoder,
}

impl OpusDecoderState {
    pub fn new() -> Result<Self> {
        let inner = opus::Decoder::new(OPUS_SAMPLE_RATE, opus::Channels::Stereo)
            .context("failed to create Opus decoder")?;
        Ok(Self { inner })
    }

    pub fn decode_frame(&mut self, packet: Option<&[u8]>) -> Result<Vec<i16>> {
        let mut out = vec![0i16; OPUS_FRAME_PCM_SAMPLES];
        let data = packet.unwrap_or(&[]);
        let decoded_per_ch = self
            .inner
            .decode(data, &mut out, false)
            .context("Opus frame decoding failed")?;
        if decoded_per_ch != OPUS_FRAME_SAMPLES_PER_CH {
            out.truncate(decoded_per_ch * OPUS_CHANNELS);
        }
        Ok(out)
    }

    /// Reconstruct the previous missing frame using in-band FEC carried inside `next_packet`.
    pub fn decode_fec(&mut self, next_packet: &[u8]) -> Result<Vec<i16>> {
        let mut out = vec![0i16; OPUS_FRAME_PCM_SAMPLES];
        let decoded_per_ch = self
            .inner
            .decode(next_packet, &mut out, true)
            .context("Opus in-band FEC decoding failed")?;
        if decoded_per_ch != OPUS_FRAME_SAMPLES_PER_CH {
            out.truncate(decoded_per_ch * OPUS_CHANNELS);
        }
        Ok(out)
    }
}

/// Bounded drop-oldest FIFO queue for real-time audio so congestion discards stale frames
/// instead of accumulating buffering delay.
pub struct DropOldestQueue<T> {
    state: Mutex<(VecDeque<T>, bool)>,
    condvar: Condvar,
    notify: Notify,
    cap: usize,
}

impl<T> DropOldestQueue<T> {
    pub fn new(cap: usize) -> Arc<Self> {
        let cap = cap.max(1);
        Arc::new(Self {
            state: Mutex::new((VecDeque::with_capacity(cap), false)),
            condvar: Condvar::new(),
            notify: Notify::new(),
            cap,
        })
    }

    /// Push `item`, evicting the oldest element if at capacity.
    /// Returns `Ok(true)` if an old item was evicted, `Ok(false)` if not, or `Err(item)` if closed.
    pub fn push_drop_oldest(&self, item: T) -> std::result::Result<bool, T> {
        let mut g = self.state.lock().unwrap();
        if g.1 {
            return Err(item);
        }
        let dropped = if g.0.len() >= self.cap {
            g.0.pop_front();
            true
        } else {
            false
        };
        g.0.push_back(item);
        drop(g);
        self.condvar.notify_one();
        self.notify.notify_one();
        Ok(dropped)
    }

    pub fn try_pop(&self) -> Option<T> {
        self.state.lock().unwrap().0.pop_front()
    }

    pub fn is_closed(&self) -> bool {
        self.state.lock().unwrap().1
    }

    pub fn blocking_pop(&self) -> Option<T> {
        let mut g = self.state.lock().unwrap();
        loop {
            if let Some(item) = g.0.pop_front() {
                return Some(item);
            }
            if g.1 {
                return None;
            }
            g = self.condvar.wait(g).unwrap();
        }
    }

    /// Cancel-safe async pop without lost wakeups.
    pub async fn pop(&self) -> Option<T> {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            {
                let mut g = self.state.lock().unwrap();
                if let Some(item) = g.0.pop_front() {
                    return Some(item);
                }
                if g.1 {
                    return None;
                }
                if notified.as_mut().enable() {
                    continue;
                }
            }
            notified.await;
        }
    }

    pub fn close(&self) {
        let mut g = self.state.lock().unwrap();
        g.1 = true;
        drop(g);
        self.condvar.notify_all();
        self.notify.notify_waiters();
    }
}

/// Write the 2-byte Audio Method B stream header (`[0x04][mic_enabled: u8]`).
pub async fn write_audio_opus_header(send: &mut SendStream, mic_enabled: bool) -> Result<()> {
    let _ = send.set_priority(AUDIO_STREAM_PRIORITY);
    send.write_all(&[MODE_AUDIO_OPUS, u8::from(mic_enabled)])
        .await
        .context("failed to write Audio Method B Opus stream header")?;
    Ok(())
}

/// Write the 2-byte Audio Method B Datagram lifecycle header (`[0x05][mic_enabled: u8]`).
pub async fn write_audio_opus_dgram_header(
    send: &mut SendStream,
    mic_enabled: bool,
) -> Result<()> {
    let _ = send.set_priority(AUDIO_STREAM_PRIORITY);
    send.write_all(&[MODE_AUDIO_OPUS_DGRAM, u8::from(mic_enabled)])
        .await
        .context("failed to write Audio Method B Opus datagram header")?;
    Ok(())
}

/// Write one length-prefixed Opus frame with a 64-bit sequence number (`[seq: u64 LE][len: u16 LE][payload]`).
pub async fn write_opus_frame(send: &mut SendStream, seq: u64, payload: &[u8]) -> Result<()> {
    if payload.len() > MAX_OPUS_PACKET_BYTES {
        bail!(
            "Opus payload length {} exceeds MAX_OPUS_PACKET_BYTES ({MAX_OPUS_PACKET_BYTES})",
            payload.len()
        );
    }
    let len_u16 = u16::try_from(payload.len())
        .with_context(|| format!("Opus payload length {} exceeds u16::MAX", payload.len()))?;
    let mut frame = BytesMut::with_capacity(10 + payload.len());
    frame.put_slice(&seq.to_le_bytes());
    frame.put_slice(&len_u16.to_le_bytes());
    frame.put_slice(payload);
    send.write_chunk(frame.freeze())
        .await
        .context("failed writing Opus frame")?;
    Ok(())
}

/// Read one framed Opus packet from a QUIC `RecvStream`, returning `Ok(None)` on clean EOF.
pub async fn read_opus_frame(recv: &mut RecvStream) -> Result<Option<(u64, Vec<u8>)>> {
    let mut header = [0u8; 10];
    if !read_exact_or_eof(recv, &mut header)
        .await
        .context("failed reading Opus frame header")?
    {
        return Ok(None);
    }
    let seq = u64::from_le_bytes(header[0..8].try_into().unwrap());
    let len = u16::from_le_bytes(header[8..10].try_into().unwrap()) as usize;
    if len > MAX_OPUS_PACKET_BYTES {
        bail!("Opus frame length {len} exceeds maximum {MAX_OPUS_PACKET_BYTES}");
    }
    let mut payload = vec![0u8; len];
    tokio::io::AsyncReadExt::read_exact(recv, &mut payload)
        .await
        .context("failed reading Opus frame payload")?;
    Ok(Some((seq, payload)))
}

async fn wait_audio_prio_change(rx: &mut Option<watch::Receiver<i32>>) {
    match rx {
        Some(r) => {
            if r.changed().await.is_err() {
                *rx = None;
                std::future::pending::<()>().await;
            }
        }
        None => std::future::pending::<()>().await,
    }
}

enum PcmSource {
    Mpsc(mpsc::Receiver<Vec<i16>>),
    DropOldest(Arc<DropOldestQueue<Vec<i16>>>),
}

impl PcmSource {
    fn blocking_recv(&mut self) -> Option<Vec<i16>> {
        match self {
            Self::Mpsc(rx) => rx.blocking_recv(),
            Self::DropOldest(q) => q.blocking_pop(),
        }
    }

    fn try_recv(&mut self) -> std::result::Result<Vec<i16>, mpsc::error::TryRecvError> {
        match self {
            Self::Mpsc(rx) => rx.try_recv(),
            Self::DropOldest(q) => match q.try_pop() {
                Some(v) => Ok(v),
                None if q.is_closed() => Err(mpsc::error::TryRecvError::Disconnected),
                None => Err(mpsc::error::TryRecvError::Empty),
            },
        }
    }

    fn close(&self) {
        if let Self::DropOldest(q) = self {
            q.close();
        }
    }
}

enum PcmSink {
    Mpsc(mpsc::Sender<Vec<i16>>),
    DropOldest(Arc<DropOldestQueue<Vec<i16>>>),
}

impl PcmSink {
    /// Push decoded or captured PCM without blocking.
    /// Returns `Ok(true)` if a frame was dropped due to backpressure, `Err(())` if closed.
    fn push_nonblocking(&self, pcm: Vec<i16>) -> std::result::Result<bool, ()> {
        match self {
            Self::Mpsc(tx) => match tx.try_send(pcm) {
                Ok(()) => Ok(false),
                Err(mpsc::error::TrySendError::Full(_)) => Ok(true),
                Err(mpsc::error::TrySendError::Closed(_)) => Err(()),
            },
            Self::DropOldest(q) => q.push_drop_oldest(pcm).map_err(|_| ()),
        }
    }

    fn close(&self) {
        if let Self::DropOldest(q) = self {
            q.close();
        }
    }
}

struct PcmSinkCloseGuard(PcmSink);

impl Drop for PcmSinkCloseGuard {
    fn drop(&mut self) {
        self.0.close();
    }
}

fn spawn_opus_encoder_thread(
    mut pcm_src: PcmSource,
    enc_queue: Arc<DropOldestQueue<Result<(u64, Bytes)>>>,
    stop_enc: Arc<AtomicBool>,
    initial_ctrl: OpusRuntimeControl,
    voip_mode: bool,
    mut ctrl_rx: Option<watch::Receiver<OpusRuntimeControl>>,
    dgram_dir: Option<u8>,
) -> Result<thread::JoinHandle<()>> {
    thread::Builder::new()
        .name("qwp-opus-enc".to_string())
        .spawn(move || {
            let mut current_ctrl = ctrl_rx
                .as_mut()
                .map(|r| *r.borrow_and_update())
                .unwrap_or(initial_ctrl);
            let mut encoder = match OpusEncoderState::new(current_ctrl.bitrate_kbps, voip_mode) {
                Ok(mut enc) => {
                    if let Err(err) = enc.apply_runtime_control(current_ctrl) {
                        let _ = enc_queue.push_drop_oldest(Err(err));
                        enc_queue.close();
                        return;
                    }
                    enc
                }
                Err(err) => {
                    let _ = enc_queue.push_drop_oldest(Err(err));
                    enc_queue.close();
                    return;
                }
            };
            let mut enc_scratch = vec![0u8; MAX_OPUS_PACKET_BYTES];
            let mut next_seq: u64 = 0;
            let mut dropped_enc: u64 = 0;
            let mut last_drop_log = Instant::now();

            while !stop_enc.load(Ordering::Relaxed) {
                let Some(pcm) = pcm_src.blocking_recv() else {
                    break;
                };
                if stop_enc.load(Ordering::Relaxed) {
                    break;
                }
                if let Some(ref mut rx) = ctrl_rx {
                    if rx.has_changed().unwrap_or(false) {
                        let next = *rx.borrow_and_update();
                        if next != current_ctrl {
                            if let Err(err) = encoder.apply_runtime_control(next) {
                                warn!(error = %err, "failed applying live Opus encoder control update");
                            } else {
                                current_ctrl = next;
                            }
                        }
                    }
                }
                let encoded_len = match encoder.encode_frame_into(&pcm, &mut enc_scratch) {
                    Ok(n) => n,
                    Err(err) => {
                        let _ = enc_queue.push_drop_oldest(Err(err));
                        break;
                    }
                };
                let frame_seq = next_seq;
                next_seq = next_seq.saturating_add(1);
                let pkt = if let Some(dir) = dgram_dir {
                    let mut buf = BytesMut::with_capacity(OPUS_DGRAM_HDR_LEN + encoded_len);
                    buf.put_u8(dir);
                    buf.put_slice(&frame_seq.to_le_bytes());
                    buf.put_slice(&enc_scratch[..encoded_len]);
                    buf.freeze()
                } else {
                    Bytes::copy_from_slice(&enc_scratch[..encoded_len])
                };
                match enc_queue.push_drop_oldest(Ok((frame_seq, pkt))) {
                    Ok(true) => dropped_enc += 1,
                    Ok(false) => {}
                    Err(_) => break,
                }
                if dropped_enc > 0 && last_drop_log.elapsed() >= Duration::from_secs(1) {
                    debug!(
                        dropped_enc,
                        seq = next_seq,
                        dgram = dgram_dir.is_some(),
                        "evicted oldest Opus encoder frames due to QUIC backpressure"
                    );
                    dropped_enc = 0;
                    last_drop_log = Instant::now();
                }
            }
            if dropped_enc > 0 {
                debug!(
                    dropped_enc,
                    seq = next_seq,
                    dgram = dgram_dir.is_some(),
                    "evicted oldest Opus encoder frames before exit"
                );
            }
            enc_queue.close();
        })
        .context("failed spawning Opus encoder thread")
}

fn spawn_opus_decoder_thread(
    dec_queue: Arc<DropOldestQueue<(u64, Bytes)>>,
    pcm_sink: PcmSink,
    use_fec: bool,
    done_tx: tokio::sync::oneshot::Sender<Result<u64>>,
) -> Result<thread::JoinHandle<()>> {
    thread::Builder::new()
        .name("qwp-opus-dec".to_string())
        .spawn(move || {
            let mut decoder = match OpusDecoderState::new() {
                Ok(dec) => dec,
                Err(err) => {
                    dec_queue.close();
                    let _ = done_tx.send(Err(err));
                    return;
                }
            };

            let mut expected_seq: u64 = 0;
            let mut output_frames: u64 = 0;
            let mut fec_frames: u64 = 0;
            let mut plc_frames: u64 = 0;
            let mut ooo_dropped: u64 = 0;
            let mut dropped_dec: u64 = 0;
            let mut last_log = Instant::now();

            while let Some((seq, payload)) = dec_queue.blocking_pop() {
                if seq < expected_seq {
                    ooo_dropped += 1;
                    continue;
                }
                if seq > expected_seq {
                    let gap = (seq - expected_seq).min(MAX_PLC_GAP_FRAMES);
                    let plc_prefix = if use_fec { gap.saturating_sub(1) } else { gap };
                    for _ in 0..plc_prefix {
                        match decoder.decode_frame(None) {
                            Ok(plc_pcm) => {
                                plc_frames += 1;
                                match pcm_sink.push_nonblocking(plc_pcm) {
                                    Ok(false) => output_frames += 1,
                                    Ok(true) => {
                                        output_frames += 1;
                                        dropped_dec += 1;
                                    }
                                    Err(()) => {
                                        dec_queue.close();
                                        let _ = done_tx.send(Ok(output_frames));
                                        return;
                                    }
                                }
                            }
                            Err(err) => {
                                dec_queue.close();
                                let _ = done_tx.send(Err(err));
                                return;
                            }
                        }
                    }
                    if use_fec && gap >= 1 {
                        let recovered = match decoder.decode_fec(&payload) {
                            Ok(pcm) if pcm.len() == OPUS_FRAME_PCM_SAMPLES => {
                                fec_frames += 1;
                                Ok(pcm)
                            }
                            _ => {
                                plc_frames += 1;
                                decoder.decode_frame(None)
                            }
                        };
                        match recovered {
                            Ok(pcm) => match pcm_sink.push_nonblocking(pcm) {
                                Ok(false) => output_frames += 1,
                                Ok(true) => {
                                    output_frames += 1;
                                    dropped_dec += 1;
                                }
                                Err(()) => {
                                    dec_queue.close();
                                    let _ = done_tx.send(Ok(output_frames));
                                    return;
                                }
                            },
                            Err(err) => {
                                dec_queue.close();
                                let _ = done_tx.send(Err(err));
                                return;
                            }
                        }
                    }
                }

                match decoder.decode_frame(Some(&payload)) {
                    Ok(pcm) => match pcm_sink.push_nonblocking(pcm) {
                        Ok(false) => output_frames += 1,
                        Ok(true) => {
                            output_frames += 1;
                            dropped_dec += 1;
                        }
                        Err(()) => {
                            dec_queue.close();
                            let _ = done_tx.send(Ok(output_frames));
                            return;
                        }
                    },
                    Err(err) => {
                        dec_queue.close();
                        let _ = done_tx.send(Err(err));
                        return;
                    }
                }
                expected_seq = seq.saturating_add(1);

                if (fec_frames > 0 || plc_frames > 0 || dropped_dec > 0 || ooo_dropped > 0)
                    && last_log.elapsed() >= Duration::from_secs(5)
                {
                    debug!(
                        fec_frames,
                        plc_frames,
                        ooo_dropped,
                        dropped_dec,
                        "Opus decoder FEC / PLC / drop stats"
                    );
                    fec_frames = 0;
                    plc_frames = 0;
                    ooo_dropped = 0;
                    dropped_dec = 0;
                    last_log = Instant::now();
                }
            }

            if fec_frames > 0 || plc_frames > 0 || dropped_dec > 0 || ooo_dropped > 0 {
                debug!(
                    fec_frames,
                    plc_frames,
                    ooo_dropped,
                    dropped_dec,
                    "Opus decoder final FEC / PLC / drop stats"
                );
            }
            let _ = done_tx.send(Ok(output_frames));
        })
        .context("failed spawning Opus decoder thread")
}

/// Encode 10 ms stereo PCM frames from `pcm_rx` into Opus packets and stream them over QUIC.
pub async fn encode_pcm_channel_to_quic(
    pcm_rx: mpsc::Receiver<Vec<i16>>,
    send: SendStream,
    bitrate_kbps: u32,
    voip_mode: bool,
) -> Result<u64> {
    encode_pcm_channel_to_quic_with_control(
        pcm_rx,
        send,
        OpusRuntimeControl {
            bitrate_kbps,
            packet_loss_perc: 0,
            dtx: false,
        },
        voip_mode,
        None,
        None,
    )
    .await
}

/// Encode 10 ms stereo PCM frames into Opus packets with live encoder and stream-priority controls.
pub async fn encode_pcm_channel_to_quic_with_control(
    mut pcm_rx: mpsc::Receiver<Vec<i16>>,
    mut send: SendStream,
    initial_ctrl: OpusRuntimeControl,
    voip_mode: bool,
    ctrl_rx: Option<watch::Receiver<OpusRuntimeControl>>,
    mut prio_rx: Option<watch::Receiver<i32>>,
) -> Result<u64> {
    let initial_prio = prio_rx
        .as_ref()
        .map(|r| *r.borrow())
        .unwrap_or(AUDIO_STREAM_PRIORITY);
    let _ = send.set_priority(initial_prio);
    let (fwd_tx, fwd_rx) = mpsc::channel::<Vec<i16>>(4);
    let pcm_pump_task = tokio::spawn(async move {
        while let Some(pcm) = pcm_rx.recv().await {
            if fwd_tx.send(pcm).await.is_err() {
                break;
            }
        }
    });
    let enc_queue = DropOldestQueue::new(OPUS_ENC_QUEUE_CAP);
    let stop_enc = Arc::new(AtomicBool::new(false));
    let enc_thread = match spawn_opus_encoder_thread(
        PcmSource::Mpsc(fwd_rx),
        Arc::clone(&enc_queue),
        Arc::clone(&stop_enc),
        initial_ctrl,
        voip_mode,
        ctrl_rx,
        None,
    ) {
        Ok(handle) => handle,
        Err(err) => {
            pcm_pump_task.abort();
            let _ = pcm_pump_task.await;
            return Err(err);
        }
    };

    let mut sent_frames: u64 = 0;
    let mut write_err: Option<anyhow::Error> = None;
    let mut peer_stopped = false;
    loop {
        tokio::select! {
            biased;
            pkt_opt = enc_queue.pop() => {
                match pkt_opt {
                    Some(Ok((frame_seq, pkt))) => {
                        if let Err(err) = write_opus_frame(&mut send, frame_seq, &pkt).await {
                            write_err = Some(err);
                            break;
                        }
                        sent_frames += 1;
                    }
                    Some(Err(err)) => {
                        write_err = Some(err);
                        break;
                    }
                    None => break,
                }
            }
            _ = send.stopped() => {
                peer_stopped = true;
                break;
            }
            _ = wait_audio_prio_change(&mut prio_rx) => {
                if let Some(ref mut rx) = prio_rx {
                    let prio = *rx.borrow_and_update();
                    let _ = send.set_priority(prio);
                }
            }
        }
    }

    stop_enc.store(true, Ordering::Relaxed);
    pcm_pump_task.abort();
    let _ = pcm_pump_task.await;
    enc_queue.close();
    let _ = send.finish();
    let join_task = tokio::task::spawn_blocking(move || {
        let _ = enc_thread.join();
    });
    if write_err.is_none() && !peer_stopped {
        let _ = join_task.await;
    } else {
        let _ = tokio::time::timeout(Duration::from_millis(200), join_task).await;
    }
    if let Some(err) = write_err {
        return Err(err);
    }
    Ok(sent_frames)
}

/// Encode 10 ms stereo PCM frames from a `DropOldestQueue` and transmit them via QUIC Datagrams.
pub async fn encode_pcm_queue_to_datagrams_with_control(
    conn: Connection,
    mut lifecycle_send: SendStream,
    dir: u8,
    pcm_queue: Arc<DropOldestQueue<Vec<i16>>>,
    initial_ctrl: OpusRuntimeControl,
    voip_mode: bool,
    ctrl_rx: Option<watch::Receiver<OpusRuntimeControl>>,
) -> Result<u64> {
    let enc_queue = DropOldestQueue::new(OPUS_ENC_DGRAM_QUEUE_CAP);
    let stop_enc = Arc::new(AtomicBool::new(false));
    let pcm_close_ref = Arc::clone(&pcm_queue);
    let enc_thread = spawn_opus_encoder_thread(
        PcmSource::DropOldest(pcm_queue),
        Arc::clone(&enc_queue),
        Arc::clone(&stop_enc),
        initial_ctrl,
        voip_mode,
        ctrl_rx,
        Some(dir),
    )?;

    let mut sent_frames: u64 = 0;
    let mut dropped_too_large: u64 = 0;
    let mut send_err: Option<anyhow::Error> = None;
    let mut last_diag_at = Instant::now();
    loop {
        tokio::select! {
            biased;
            pkt_opt = enc_queue.pop() => {
                match pkt_opt {
                    Some(Ok((_frame_seq, pkt))) => {
                        match conn.send_datagram(pkt) {
                            Ok(()) => {
                                sent_frames += 1;
                            }
                            Err(quinn::SendDatagramError::TooLarge) => {
                                dropped_too_large += 1;
                            }
                            Err(quinn::SendDatagramError::UnsupportedByPeer)
                            | Err(quinn::SendDatagramError::Disabled) => {
                                send_err = Some(anyhow!("peer does not support QUIC datagrams"));
                                break;
                            }
                            Err(quinn::SendDatagramError::ConnectionLost(e)) => {
                                send_err = Some(anyhow!("QUIC connection lost sending audio datagram: {e}"));
                                break;
                            }
                        }
                    }
                    Some(Err(err)) => {
                        send_err = Some(err);
                        break;
                    }
                    None => break,
                }
            }
            _ = lifecycle_send.stopped() => {
                break;
            }
        }
        if last_diag_at.elapsed() >= PLAYBACK_DIAG_INTERVAL {
            debug!(
                dir,
                dgram_tx = sent_frames,
                dropped_too_large,
                "Opus datagram tx health"
            );
            last_diag_at = Instant::now();
        }
    }

    stop_enc.store(true, Ordering::Relaxed);
    pcm_close_ref.close();
    enc_queue.close();
    let _ = lifecycle_send.finish();
    let join_task = tokio::task::spawn_blocking(move || {
        let _ = enc_thread.join();
    });
    let _ = tokio::time::timeout(Duration::from_millis(200), join_task).await;
    if let Some(err) = send_err {
        return Err(err);
    }
    Ok(sent_frames)
}

/// Receive framed Opus packets from QUIC, apply PLC on sequence gaps, and forward decoded PCM to `pcm_tx`.
pub async fn decode_quic_to_pcm_channel(
    mut recv: RecvStream,
    pcm_tx: mpsc::Sender<Vec<i16>>,
) -> Result<u64> {
    let dec_queue = DropOldestQueue::new(OPUS_DEC_QUEUE_CAP);
    let (done_tx, done_rx) = tokio::sync::oneshot::channel::<Result<u64>>();
    let dec_thread = spawn_opus_decoder_thread(
        Arc::clone(&dec_queue),
        PcmSink::Mpsc(pcm_tx),
        false,
        done_tx,
    )?;

    tokio::pin!(done_rx);
    let mut decoder_result: Option<Result<u64>> = None;
    let mut read_res: Result<()> = Ok(());
    loop {
        tokio::select! {
            biased;
            res = &mut done_rx => {
                decoder_result = Some(
                    res.map_err(|_| anyhow!("Opus decoder thread exited unexpectedly"))
                        .and_then(|r| r),
                );
                break;
            }
            frame_res = read_opus_frame(&mut recv) => {
                match frame_res {
                    Ok(Some((seq, payload))) => {
                        if dec_queue.push_drop_oldest((seq, Bytes::from(payload))).is_err() {
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(err) => {
                        read_res = Err(err);
                        break;
                    }
                }
            }
        }
    }
    dec_queue.close();

    let frames = match decoder_result {
        Some(res) => res,
        None => done_rx
            .await
            .map_err(|_| anyhow!("Opus decoder thread exited unexpectedly"))
            .and_then(|r| r),
    };
    let _ = tokio::task::spawn_blocking(move || {
        let _ = dec_thread.join();
    })
    .await;
    read_res?;
    frames
}

/// Receive Opus QUIC datagrams for `expected_dir`, recover gaps with Inband FEC + PLC, and push PCM
/// into `pcm_queue`.
pub async fn decode_datagrams_to_pcm_queue(
    conn: Connection,
    mut lifecycle_recv: RecvStream,
    expected_dir: u8,
    pcm_queue: Arc<DropOldestQueue<Vec<i16>>>,
) -> Result<u64> {
    let dec_queue = DropOldestQueue::new(OPUS_DEC_DGRAM_QUEUE_CAP);
    let (done_tx, done_rx) = tokio::sync::oneshot::channel::<Result<u64>>();
    let pcm_close_ref = Arc::clone(&pcm_queue);
    let dec_thread = spawn_opus_decoder_thread(
        Arc::clone(&dec_queue),
        PcmSink::DropOldest(pcm_queue),
        true,
        done_tx,
    )?;

    tokio::pin!(done_rx);
    let mut decoder_result: Option<Result<u64>> = None;
    let mut dgram_rx: u64 = 0;
    let mut dropped_dec_q: u64 = 0;
    let mut eof_buf = [0u8; 16];
    let mut last_diag_at = Instant::now();
    loop {
        tokio::select! {
            biased;
            res = &mut done_rx => {
                decoder_result = Some(
                    res.map_err(|_| anyhow!("Opus datagram decoder thread exited unexpectedly"))
                        .and_then(|r| r),
                );
                break;
            }
            res = conn.read_datagram() => {
                match res {
                    Ok(dgram) => {
                        if dgram.len() < OPUS_DGRAM_HDR_LEN || dgram[0] != expected_dir {
                            continue;
                        }
                        let seq = u64::from_le_bytes(dgram[1..9].try_into().unwrap());
                        let payload = dgram.slice(OPUS_DGRAM_HDR_LEN..);
                        if payload.len() > MAX_OPUS_PACKET_BYTES {
                            continue;
                        }
                        dgram_rx += 1;
                        match dec_queue.push_drop_oldest((seq, payload)) {
                            Ok(true) => dropped_dec_q += 1,
                            Ok(false) => {}
                            Err(_) => break,
                        }
                    }
                    Err(err) => {
                        debug!(dir = expected_dir, error = %err, "Opus datagram rx ended");
                        break;
                    }
                }
            }
            _ = lifecycle_recv.read(&mut eof_buf) => {
                break;
            }
        }
        if last_diag_at.elapsed() >= PLAYBACK_DIAG_INTERVAL {
            debug!(
                dir = expected_dir,
                dgram_rx,
                dropped_dec_q,
                "Opus datagram rx health"
            );
            last_diag_at = Instant::now();
        }
    }

    dec_queue.close();
    let frames = match decoder_result {
        Some(res) => res,
        None => done_rx
            .await
            .map_err(|_| anyhow!("Opus datagram decoder thread exited unexpectedly"))
            .and_then(|r| r),
    };
    pcm_close_ref.close();
    let _ = tokio::task::spawn_blocking(move || {
        let _ = dec_thread.join();
    })
    .await;
    frames
}

/// Server-side PulseAudio/PipeWire virtual sink & optional virtual mic created via `pactl`.
pub struct ServerOpusVirtualAudio {
    module_ids: Vec<String>,
    pub sink_name: String,
    pub sink_monitor: String,
    pub mic_sink_name: Option<String>,
    pub mic_source_name: Option<String>,
}

impl ServerOpusVirtualAudio {
    pub fn new(session_id: &str, enable_mic: bool) -> Result<Self> {
        let sanitized_id: String = session_id
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect();
        let sink_name = format!("qwp_sink_{sanitized_id}");
        let sink_monitor = format!("{sink_name}.monitor");
        let mut module_ids = Vec::new();

        let sink_mod = load_null_sink(&sink_name, "QuicWaypipeSink")?;
        module_ids.push(sink_mod);

        let (mic_sink_name, mic_source_name) = if enable_mic {
            let mic_name = format!("qwp_mic_{sanitized_id}");
            match load_null_sink(&mic_name, "QuicWaypipeMic") {
                Ok(mic_mod) => {
                    module_ids.push(mic_mod);
                    let src = format!("{mic_name}.monitor");
                    (Some(mic_name), Some(src))
                }
                Err(err) => {
                    for id in module_ids {
                        unload_pactl_module(&id);
                    }
                    return Err(err);
                }
            }
        } else {
            (None, None)
        };

        Ok(Self {
            module_ids,
            sink_name,
            sink_monitor,
            mic_sink_name,
            mic_source_name,
        })
    }
}

impl Drop for ServerOpusVirtualAudio {
    fn drop(&mut self) {
        for id in self.module_ids.iter().rev() {
            unload_pactl_module(id);
        }
    }
}

fn null_sink_pactl_args(sink_name: &str, description: &str, with_format: bool) -> Vec<String> {
    let mut args = vec![
        "load-module".to_string(),
        "module-null-sink".to_string(),
        format!("sink_name={sink_name}"),
        format!("sink_properties=device.description={description}"),
    ];
    if with_format {
        args.push(format!("rate={OPUS_SAMPLE_RATE}"));
        args.push(format!("channels={OPUS_CHANNELS}"));
        args.push("format=s16le".to_string());
    }
    args
}

fn run_pactl_load_null_sink_with_bin(
    pactl_bin: &str,
    args: &[String],
    sink_name: &str,
) -> std::result::Result<String, (bool, anyhow::Error)> {
    let out = match Command::new(pactl_bin).args(args).output() {
        Ok(out) => out,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err((
                false,
                anyhow!(
                    "`{pactl_bin}` command not found on remote host (install pulseaudio-utils or pipewire-pulse, or set audio forwarding to none/pulse)"
                ),
            ));
        }
        Err(err) => {
            return Err((
                false,
                anyhow!(err).context(format!("failed to execute `{pactl_bin} load-module`")),
            ));
        }
    };

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let trimmed = stderr.trim();
        let hint = if trimmed.contains("Connection refused")
            || trimmed.contains("Connection failure")
            || trimmed.contains("No such entity")
        {
            " (ensure PulseAudio or PipeWire-Pulse daemon is running for the remote user)"
        } else {
            ""
        };
        return Err((
            true,
            anyhow!(
                "`{pactl_bin} load-module module-null-sink` failed ({}): {trimmed}{hint}",
                out.status
            ),
        ));
    }

    let id = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if id.is_empty() {
        return Err((
            true,
            anyhow!("`{pactl_bin} load-module` returned empty module ID for {sink_name}"),
        ));
    }
    Ok(id)
}

fn load_null_sink_with_bin(pactl_bin: &str, sink_name: &str, description: &str) -> Result<String> {
    let args_with_fmt = null_sink_pactl_args(sink_name, description, true);
    match run_pactl_load_null_sink_with_bin(pactl_bin, &args_with_fmt, sink_name) {
        Ok(id) => Ok(id),
        Err((should_retry_legacy, err)) => {
            if !should_retry_legacy {
                return Err(err);
            }
            debug!(
                sink = %sink_name,
                error = %err,
                "module-null-sink with explicit format failed; retrying without explicit format"
            );
            let legacy_args = null_sink_pactl_args(sink_name, description, false);
            run_pactl_load_null_sink_with_bin(pactl_bin, &legacy_args, sink_name).map_err(|(_, e)| e)
        }
    }
}

fn load_null_sink(sink_name: &str, description: &str) -> Result<String> {
    load_null_sink_with_bin("pactl", sink_name, description)
}

fn unload_pactl_module(module_id: &str) {
    let _ = Command::new("pactl")
        .args(["unload-module", module_id])
        .output();
}

fn capture_buffer_attr() -> BufferAttr {
    // Bound PulseAudio capture buffering (20 x 10 ms = 200 ms) while requesting 10 ms fragments per Opus frame.
    BufferAttr {
        maxlength: (OPUS_FRAME_BYTES * 20) as u32,
        tlength: u32::MAX,
        prebuf: u32::MAX,
        minreq: u32::MAX,
        fragsize: OPUS_FRAME_BYTES as u32,
    }
}

fn playback_buffer_attr() -> BufferAttr {
    // Target ~60 ms playback buffer (~3x PipeWire's 21.33 ms default quantum) with 30 ms prebuf
    // so VM virtual audio jitter does not trigger periodic underruns.
    BufferAttr {
        maxlength: (OPUS_FRAME_BYTES * 16) as u32,
        tlength: (OPUS_FRAME_BYTES * 6) as u32,
        prebuf: (OPUS_FRAME_BYTES * 3) as u32,
        minreq: OPUS_FRAME_BYTES as u32,
        fragsize: u32::MAX,
    }
}

fn pulse_spec() -> Spec {
    Spec {
        format: Format::S16le,
        channels: OPUS_CHANNELS as u8,
        rate: OPUS_SAMPLE_RATE,
    }
}

/// Linearly resample interleaved stereo S16LE PCM to `out_frames` per channel, preserving exact endpoints.
fn resample_stereo_pcm(pcm: &[i16], out_frames: usize) -> Vec<i16> {
    if !pcm.len().is_multiple_of(OPUS_CHANNELS) {
        return pcm.to_vec();
    }
    let in_frames = pcm.len() / OPUS_CHANNELS;
    if in_frames < 2 || out_frames < 2 || out_frames == in_frames {
        return pcm.to_vec();
    }

    let mut out = Vec::with_capacity(out_frames * OPUS_CHANNELS);
    let max_in = (in_frames - 1) as f64;
    let denom = (out_frames - 1) as f64;
    for i in 0..out_frames {
        if i == 0 {
            out.extend_from_slice(&pcm[..OPUS_CHANNELS]);
            continue;
        }
        if i == out_frames - 1 {
            let last = (in_frames - 1) * OPUS_CHANNELS;
            out.extend_from_slice(&pcm[last..last + OPUS_CHANNELS]);
            continue;
        }
        let pos = (i as f64) * max_in / denom;
        let idx0 = (pos.floor() as usize).min(in_frames - 1);
        let idx1 = (idx0 + 1).min(in_frames - 1);
        let frac = pos - (idx0 as f64);
        for ch in 0..OPUS_CHANNELS {
            let s0 = pcm[idx0 * OPUS_CHANNELS + ch] as f64;
            let s1 = pcm[idx1 * OPUS_CHANNELS + ch] as f64;
            let sample = (s0 + (s1 - s0) * frac)
                .round()
                .clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16;
            out.push(sample);
        }
    }
    out
}

fn apply_stereo_fade_in(pcm: &mut [i16], fade_frames: usize) {
    let total_frames = pcm.len() / OPUS_CHANNELS;
    let count = fade_frames.min(total_frames);
    if count == 0 {
        return;
    }
    for i in 0..count {
        let gain = (i as f64) / (count as f64);
        for ch in 0..OPUS_CHANNELS {
            let idx = i * OPUS_CHANNELS + ch;
            pcm[idx] = ((pcm[idx] as f64) * gain)
                .round()
                .clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16;
        }
    }
}

fn apply_stereo_crossfade(from: &[i16], to: &mut [i16], fade_frames: usize) {
    let avail = (from.len() / OPUS_CHANNELS).min(to.len() / OPUS_CHANNELS);
    let count = fade_frames.min(avail);
    if count == 0 {
        return;
    }
    for i in 0..count {
        let alpha = (i as f64) / (count as f64);
        for ch in 0..OPUS_CHANNELS {
            let idx = i * OPUS_CHANNELS + ch;
            let a = from[idx] as f64;
            let b = to[idx] as f64;
            to[idx] = (a * (1.0 - alpha) + b * alpha)
                .round()
                .clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16;
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DriftMode {
    Normal,
    Stretching,
    Shrinking,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct PlaybackStats {
    frames_played: u64,
    underruns: u64,
    overflow_skips: u64,
    drift_stretch_frames: u64,
    drift_shrink_frames: u64,
}

struct PlaybackPlayoutController {
    queue: VecDeque<Vec<i16>>,
    primed: bool,
    drift_mode: DriftMode,
    low_streak: u32,
    high_streak: u32,
    stats: PlaybackStats,
}

impl PlaybackPlayoutController {
    fn new() -> Self {
        Self {
            queue: VecDeque::with_capacity(OPUS_PLAYBACK_QUEUE_CAP),
            primed: false,
            drift_mode: DriftMode::Normal,
            low_streak: 0,
            high_streak: 0,
            stats: PlaybackStats::default(),
        }
    }

    fn push_frame(&mut self, frame: Vec<i16>) {
        self.queue.push_back(frame);
        if !self.primed && self.queue.len() >= PLAYBACK_PREFILL_FRAMES {
            self.primed = true;
        }
    }

    fn force_prime(&mut self) {
        self.primed = true;
    }

    fn is_primed(&self) -> bool {
        self.primed
    }

    fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    fn len(&self) -> usize {
        self.queue.len()
    }

    fn record_underrun(&mut self) {
        self.stats.underruns += 1;
    }

    fn stats(&self) -> PlaybackStats {
        self.stats
    }

    fn update_drift_mode(&mut self, remaining_frames: usize) {
        match self.drift_mode {
            DriftMode::Normal => {
                if remaining_frames <= PLAYBACK_LOW_WATER_FRAMES {
                    self.low_streak += 1;
                    self.high_streak = 0;
                    if self.low_streak >= PLAYBACK_DRIFT_HYSTERESIS_FRAMES {
                        self.drift_mode = DriftMode::Stretching;
                    }
                } else if remaining_frames >= PLAYBACK_HIGH_WATER_FRAMES {
                    self.high_streak += 1;
                    self.low_streak = 0;
                    if self.high_streak >= PLAYBACK_DRIFT_HYSTERESIS_FRAMES {
                        self.drift_mode = DriftMode::Shrinking;
                    }
                } else {
                    self.low_streak = 0;
                    self.high_streak = 0;
                }
            }
            DriftMode::Stretching => {
                if remaining_frames >= PLAYBACK_RELEASE_LOW_FRAMES {
                    self.drift_mode = DriftMode::Normal;
                    self.low_streak = 0;
                    self.high_streak = 0;
                }
            }
            DriftMode::Shrinking => {
                if remaining_frames <= PLAYBACK_RELEASE_HIGH_FRAMES {
                    self.drift_mode = DriftMode::Normal;
                    self.low_streak = 0;
                    self.high_streak = 0;
                }
            }
        }
    }

    fn pop_playout_frame(&mut self, apply_underrun_fade_in: bool) -> Option<Vec<i16>> {
        if !self.primed || self.queue.is_empty() {
            return None;
        }

        let mut frame = if self.queue.len() >= PLAYBACK_OVERFLOW_DROP_FRAMES {
            let first_dropped = self.queue.pop_front()?;
            self.stats.overflow_skips += 1;
            while self.queue.len() > PLAYBACK_PREFILL_FRAMES {
                if self.queue.pop_front().is_some() {
                    self.stats.overflow_skips += 1;
                }
            }
            let mut next = self.queue.pop_front()?;
            apply_stereo_crossfade(
                &first_dropped,
                &mut next,
                PLAYBACK_CROSSFADE_SAMPLES_PER_CH,
            );
            self.low_streak = 0;
            self.high_streak = 0;
            self.drift_mode = DriftMode::Normal;
            next
        } else {
            let mut next = self.queue.pop_front()?;
            self.update_drift_mode(self.queue.len());

            if next.len().is_multiple_of(OPUS_CHANNELS) {
                let in_frames = next.len() / OPUS_CHANNELS;
                if in_frames >= 2 {
                    match self.drift_mode {
                        DriftMode::Normal => {}
                        DriftMode::Stretching => {
                            next = resample_stereo_pcm(&next, in_frames + 1);
                            self.stats.drift_stretch_frames += 1;
                        }
                        DriftMode::Shrinking => {
                            if in_frames > 2 {
                                next = resample_stereo_pcm(&next, in_frames - 1);
                                self.stats.drift_shrink_frames += 1;
                            }
                        }
                    }
                }
            }
            next
        };

        if apply_underrun_fade_in {
            apply_stereo_fade_in(&mut frame, PLAYBACK_FADE_IN_SAMPLES_PER_CH);
        }
        self.stats.frames_played += 1;
        Some(frame)
    }
}

fn spawn_pulse_record_worker(
    device: Option<String>,
    stream_name: &str,
    pcm_sink: PcmSink,
    err_tx: Option<mpsc::Sender<String>>,
) -> Arc<AtomicBool> {
    let stop = Arc::new(AtomicBool::new(false));
    let stop_clone = Arc::clone(&stop);
    let stream_name = stream_name.to_string();
    let close_on_spawn_err = match &pcm_sink {
        PcmSink::DropOldest(q) => Some(Arc::clone(q)),
        PcmSink::Mpsc(_) => None,
    };
    let err_tx_spawn = err_tx.clone();
    let stream_name_spawn = stream_name.clone();

    if let Err(err) = thread::Builder::new()
        .name(format!("qwp-pa-rec-{stream_name}"))
        .spawn(move || {
            let sink_guard = PcmSinkCloseGuard(pcm_sink);
            let spec = pulse_spec();
            let attr = capture_buffer_attr();
            let dev_ref = device.as_deref();
            let simple = match Simple::new(
                None,
                APP_NAME,
                Direction::Record,
                dev_ref,
                &stream_name,
                &spec,
                None,
                Some(&attr),
            ) {
                Ok(s) => s,
                Err(err) => {
                    let msg = format!(
                        "failed opening PulseAudio/PipeWire record stream ({stream_name}): {err:?}"
                    );
                    warn!(stream = %stream_name, ?err, "failed opening PulseAudio record stream");
                    if let Some(ref tx) = err_tx {
                        let _ = tx.try_send(msg);
                    }
                    return;
                }
            };

            let mut byte_buf = vec![0u8; OPUS_FRAME_BYTES];
            let mut dropped_capture: u64 = 0;
            let mut last_drop_log = Instant::now();
            while !stop_clone.load(Ordering::Relaxed) {
                if let Err(err) = simple.read(&mut byte_buf) {
                    debug!(stream = %stream_name, ?err, "PulseAudio record read ended");
                    if !stop_clone.load(Ordering::Relaxed) {
                        if let Some(ref tx) = err_tx {
                            let _ = tx.try_send(format!(
                                "PulseAudio/PipeWire record stream ({stream_name}) failed: {err:?}"
                            ));
                        }
                    }
                    break;
                }
                let mut pcm = Vec::with_capacity(OPUS_FRAME_PCM_SAMPLES);
                for chunk in byte_buf.chunks_exact(2) {
                    pcm.push(i16::from_le_bytes([chunk[0], chunk[1]]));
                }
                match sink_guard.0.push_nonblocking(pcm) {
                    Ok(false) => {}
                    Ok(true) => dropped_capture += 1,
                    Err(()) => break,
                }
                if dropped_capture > 0 && last_drop_log.elapsed() >= Duration::from_secs(1) {
                    debug!(
                        stream = %stream_name,
                        dropped_capture,
                        "dropped/evicted PulseAudio capture frames due to encoder queue full"
                    );
                    dropped_capture = 0;
                    last_drop_log = Instant::now();
                }
            }
        })
    {
        let msg = format!(
            "failed spawning PulseAudio record thread ({stream_name_spawn}): {err}"
        );
        warn!(error = %err, "failed spawning PulseAudio record thread");
        if let Some(ref tx) = err_tx_spawn {
            let _ = tx.try_send(msg);
        }
        if let Some(q) = close_on_spawn_err {
            q.close();
        }
    }

    stop
}

/// Spawn an OS thread capturing 10 ms 48 kHz stereo PCM frames into a bounded `mpsc` channel.
pub fn spawn_pulse_record_thread(
    device: Option<String>,
    stream_name: &str,
) -> (mpsc::Receiver<Vec<i16>>, Arc<AtomicBool>) {
    spawn_pulse_record_thread_with_err(device, stream_name, None)
}

/// Spawn an OS thread capturing 10 ms 48 kHz stereo PCM frames into a bounded `mpsc` channel,
/// reporting stream setup/read failures onto `err_tx`.
pub fn spawn_pulse_record_thread_with_err(
    device: Option<String>,
    stream_name: &str,
    err_tx: Option<mpsc::Sender<String>>,
) -> (mpsc::Receiver<Vec<i16>>, Arc<AtomicBool>) {
    let (pcm_tx, pcm_rx) = mpsc::channel::<Vec<i16>>(OPUS_CAPTURE_QUEUE_CAP);
    let stop = spawn_pulse_record_worker(device, stream_name, PcmSink::Mpsc(pcm_tx), err_tx);
    (pcm_rx, stop)
}

/// Spawn an OS thread capturing 10 ms 48 kHz stereo PCM frames into a `DropOldestQueue`.
pub fn spawn_pulse_record_queue(
    device: Option<String>,
    stream_name: &str,
) -> (Arc<DropOldestQueue<Vec<i16>>>, Arc<AtomicBool>) {
    spawn_pulse_record_queue_with_err(device, stream_name, None)
}

/// Spawn an OS thread capturing 10 ms 48 kHz stereo PCM frames into a `DropOldestQueue`,
/// reporting stream setup/read failures onto `err_tx`.
pub fn spawn_pulse_record_queue_with_err(
    device: Option<String>,
    stream_name: &str,
    err_tx: Option<mpsc::Sender<String>>,
) -> (Arc<DropOldestQueue<Vec<i16>>>, Arc<AtomicBool>) {
    let q = DropOldestQueue::new(OPUS_CAPTURE_QUEUE_CAP);
    let stop = spawn_pulse_record_worker(
        device,
        stream_name,
        PcmSink::DropOldest(Arc::clone(&q)),
        err_tx,
    );
    (q, stop)
}

fn log_playback_health(
    stream_name: &str,
    simple: &Simple,
    prev: &PlaybackStats,
    cur: PlaybackStats,
    queue_len: usize,
) {
    let d_frames = cur.frames_played - prev.frames_played;
    let d_underruns = cur.underruns - prev.underruns;
    let d_overflow = cur.overflow_skips - prev.overflow_skips;
    let d_stretch = cur.drift_stretch_frames - prev.drift_stretch_frames;
    let d_shrink = cur.drift_shrink_frames - prev.drift_shrink_frames;
    let pulse_latency_ms = simple.get_latency().ok().map(|us| (us.0 as f64) / 1000.0);

    if d_underruns > 0 || d_overflow > 0 {
        warn!(
            stream = %stream_name,
            frames_played = d_frames,
            queue_len,
            underruns = d_underruns,
            overflow_skips = d_overflow,
            drift_stretch_frames = d_stretch,
            drift_shrink_frames = d_shrink,
            ?pulse_latency_ms,
            "PulseAudio playback health warning"
        );
    } else {
        debug!(
            stream = %stream_name,
            frames_played = d_frames,
            queue_len,
            underruns = d_underruns,
            overflow_skips = d_overflow,
            drift_stretch_frames = d_stretch,
            drift_shrink_frames = d_shrink,
            ?pulse_latency_ms,
            "PulseAudio playback health"
        );
    }
}

fn spawn_pulse_playback_worker(
    device: Option<String>,
    stream_name: &str,
    mut pcm_src: PcmSource,
    err_tx: Option<mpsc::Sender<String>>,
) -> Arc<AtomicBool> {
    let stop = Arc::new(AtomicBool::new(false));
    let stop_clone = Arc::clone(&stop);
    let stream_name = stream_name.to_string();
    let err_tx_spawn = err_tx.clone();
    let stream_name_spawn = stream_name.clone();

    if let Err(err) = thread::Builder::new()
        .name(format!("qwp-pa-play-{stream_name}"))
        .spawn(move || {
            let spec = pulse_spec();
            let attr = playback_buffer_attr();
            let dev_ref = device.as_deref();
            let simple = match Simple::new(
                None,
                APP_NAME,
                Direction::Playback,
                dev_ref,
                &stream_name,
                &spec,
                None,
                Some(&attr),
            ) {
                Ok(s) => s,
                Err(err) => {
                    let msg = format!(
                        "failed opening PulseAudio/PipeWire playback stream ({stream_name}): {err:?}"
                    );
                    warn!(stream = %stream_name, ?err, "failed opening PulseAudio playback stream");
                    if let Some(ref tx) = err_tx {
                        let _ = tx.try_send(msg);
                    }
                    pcm_src.close();
                    return;
                }
            };

            let mut controller = PlaybackPlayoutController::new();
            let mut rx_closed = false;

            while !stop_clone.load(Ordering::Relaxed) && !controller.is_primed() {
                let Some(pcm) = pcm_src.blocking_recv() else {
                    rx_closed = true;
                    controller.force_prime();
                    break;
                };
                if stop_clone.load(Ordering::Relaxed) {
                    break;
                }
                controller.push_frame(pcm);
                loop {
                    match pcm_src.try_recv() {
                        Ok(more) => controller.push_frame(more),
                        Err(mpsc::error::TryRecvError::Empty) => break,
                        Err(mpsc::error::TryRecvError::Disconnected) => {
                            rx_closed = true;
                            controller.force_prime();
                            break;
                        }
                    }
                }
            }

            let mut byte_buf = Vec::with_capacity((OPUS_FRAME_PCM_SAMPLES + OPUS_CHANNELS) * 2);
            let mut pending_fade_in = false;
            let mut last_diag_at = Instant::now();
            let mut prev_stats = controller.stats();

            while !stop_clone.load(Ordering::Relaxed) {
                if !rx_closed {
                    loop {
                        match pcm_src.try_recv() {
                            Ok(pcm) => controller.push_frame(pcm),
                            Err(mpsc::error::TryRecvError::Empty) => break,
                            Err(mpsc::error::TryRecvError::Disconnected) => {
                                rx_closed = true;
                                break;
                            }
                        }
                    }
                }

                if controller.is_empty() {
                    if rx_closed {
                        break;
                    }
                    let wait_start = Instant::now();
                    let Some(pcm) = pcm_src.blocking_recv() else {
                        break;
                    };
                    if stop_clone.load(Ordering::Relaxed) {
                        break;
                    }
                    if wait_start.elapsed() >= PLAYBACK_UNDERRUN_WAIT_THRESHOLD {
                        controller.record_underrun();
                        pending_fade_in = true;
                    }
                    controller.push_frame(pcm);
                    loop {
                        match pcm_src.try_recv() {
                            Ok(more) => controller.push_frame(more),
                            Err(mpsc::error::TryRecvError::Empty) => break,
                            Err(mpsc::error::TryRecvError::Disconnected) => {
                                rx_closed = true;
                                break;
                            }
                        }
                    }
                }

                let Some(pcm) = controller.pop_playout_frame(std::mem::take(&mut pending_fade_in))
                else {
                    continue;
                };

                byte_buf.clear();
                for sample in pcm {
                    byte_buf.extend_from_slice(&sample.to_le_bytes());
                }
                if let Err(err) = simple.write(&byte_buf) {
                    debug!(stream = %stream_name, ?err, "PulseAudio playback write ended");
                    if !stop_clone.load(Ordering::Relaxed) {
                        if let Some(ref tx) = err_tx {
                            let _ = tx.try_send(format!(
                                "PulseAudio/PipeWire playback stream ({stream_name}) failed: {err:?}"
                            ));
                        }
                    }
                    break;
                }

                if last_diag_at.elapsed() >= PLAYBACK_DIAG_INTERVAL {
                    let cur = controller.stats();
                    log_playback_health(&stream_name, &simple, &prev_stats, cur, controller.len());
                    prev_stats = cur;
                    last_diag_at = Instant::now();
                }
            }

            pcm_src.close();
            if !stop_clone.load(Ordering::Relaxed) {
                let _ = simple.drain();
            }
        })
    {
        let msg = format!(
            "failed spawning PulseAudio playback thread ({stream_name_spawn}): {err}"
        );
        warn!(error = %err, "failed spawning PulseAudio playback thread");
        if let Some(ref tx) = err_tx_spawn {
            let _ = tx.try_send(msg);
        }
    }

    stop
}

/// Spawn an OS thread playing back 10 ms 48 kHz stereo PCM frames from a bounded `mpsc` channel.
pub fn spawn_pulse_playback_thread(
    device: Option<String>,
    stream_name: &str,
) -> (mpsc::Sender<Vec<i16>>, Arc<AtomicBool>) {
    spawn_pulse_playback_thread_with_err(device, stream_name, None)
}

/// Spawn an OS thread playing back 10 ms 48 kHz stereo PCM frames from a bounded `mpsc` channel,
/// reporting stream setup/write failures onto `err_tx`.
pub fn spawn_pulse_playback_thread_with_err(
    device: Option<String>,
    stream_name: &str,
    err_tx: Option<mpsc::Sender<String>>,
) -> (mpsc::Sender<Vec<i16>>, Arc<AtomicBool>) {
    let (pcm_tx, pcm_rx) = mpsc::channel::<Vec<i16>>(OPUS_PLAYBACK_QUEUE_CAP);
    let stop = spawn_pulse_playback_worker(device, stream_name, PcmSource::Mpsc(pcm_rx), err_tx);
    (pcm_tx, stop)
}

/// Spawn an OS thread playing back 10 ms 48 kHz stereo PCM frames from a `DropOldestQueue`.
pub fn spawn_pulse_playback_queue(
    device: Option<String>,
    stream_name: &str,
) -> (Arc<DropOldestQueue<Vec<i16>>>, Arc<AtomicBool>) {
    spawn_pulse_playback_queue_with_err(device, stream_name, None)
}

/// Spawn an OS thread playing back 10 ms 48 kHz stereo PCM frames from a `DropOldestQueue`,
/// reporting stream setup/write failures onto `err_tx`.
pub fn spawn_pulse_playback_queue_with_err(
    device: Option<String>,
    stream_name: &str,
    err_tx: Option<mpsc::Sender<String>>,
) -> (Arc<DropOldestQueue<Vec<i16>>>, Arc<AtomicBool>) {
    let q = DropOldestQueue::new(OPUS_PLAYBACK_QUEUE_CAP);
    let stop = spawn_pulse_playback_worker(
        device,
        stream_name,
        PcmSource::DropOldest(Arc::clone(&q)),
        err_tx,
    );
    (q, stop)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn constant_stereo_frame(val: i16) -> Vec<i16> {
        vec![val; OPUS_FRAME_PCM_SAMPLES]
    }

    fn sine_stereo_frame(freq_hz: f64) -> Vec<i16> {
        let mut pcm = Vec::with_capacity(OPUS_FRAME_PCM_SAMPLES);
        for i in 0..OPUS_FRAME_SAMPLES_PER_CH {
            let t = (i as f64) / (OPUS_SAMPLE_RATE as f64);
            let sample = ((2.0 * std::f64::consts::PI * freq_hz * t).sin() * 12_000.0) as i16;
            pcm.push(sample);
            pcm.push(-sample);
        }
        pcm
    }

    #[test]
    fn test_buffer_attr_capture_vs_playback() {
        let cap = capture_buffer_attr();
        assert_eq!(cap.maxlength, (OPUS_FRAME_BYTES * 20) as u32);
        assert_eq!(cap.tlength, u32::MAX);
        assert_eq!(cap.prebuf, u32::MAX);
        assert_eq!(cap.minreq, u32::MAX);
        assert_eq!(cap.fragsize, OPUS_FRAME_BYTES as u32);

        let play = playback_buffer_attr();
        assert_eq!(play.maxlength, (OPUS_FRAME_BYTES * 16) as u32);
        assert_eq!(play.tlength, (OPUS_FRAME_BYTES * 6) as u32);
        assert_eq!(play.prebuf, (OPUS_FRAME_BYTES * 3) as u32);
        assert_eq!(play.minreq, OPUS_FRAME_BYTES as u32);
        assert_eq!(play.fragsize, u32::MAX);
    }

    #[test]
    fn test_null_sink_pactl_args() {
        let with_fmt = null_sink_pactl_args("qwp_sink_1", "QuicWaypipeSink", true);
        assert_eq!(
            with_fmt,
            vec![
                "load-module",
                "module-null-sink",
                "sink_name=qwp_sink_1",
                "sink_properties=device.description=QuicWaypipeSink",
                "rate=48000",
                "channels=2",
                "format=s16le",
            ]
        );

        let legacy = null_sink_pactl_args("qwp_sink_1", "QuicWaypipeSink", false);
        assert_eq!(
            legacy,
            vec![
                "load-module",
                "module-null-sink",
                "sink_name=qwp_sink_1",
                "sink_properties=device.description=QuicWaypipeSink",
            ]
        );
    }

    #[test]
    fn test_resample_stereo_pcm_endpoints_and_smoothness() {
        let input = sine_stereo_frame(440.0);

        let same = resample_stereo_pcm(&input, OPUS_FRAME_SAMPLES_PER_CH);
        assert_eq!(same, input);

        for target_frames in [OPUS_FRAME_SAMPLES_PER_CH + 1, OPUS_FRAME_SAMPLES_PER_CH - 1] {
            let out = resample_stereo_pcm(&input, target_frames);
            assert_eq!(out.len(), target_frames * OPUS_CHANNELS);
            assert_eq!(&out[..OPUS_CHANNELS], &input[..OPUS_CHANNELS]);
            assert_eq!(
                &out[out.len() - OPUS_CHANNELS..],
                &input[input.len() - OPUS_CHANNELS..]
            );

            // Adjacent sample deltas on a 440 Hz @ 48 kHz sine (amplitude 12000) should stay bounded.
            for frame_idx in 1..target_frames {
                for ch in 0..OPUS_CHANNELS {
                    let prev = out[(frame_idx - 1) * OPUS_CHANNELS + ch];
                    let curr = out[frame_idx * OPUS_CHANNELS + ch];
                    assert!(
                        (curr - prev).abs() < 1200,
                        "excessive discontinuity at frame {frame_idx} ch {ch}: prev={prev}, curr={curr}"
                    );
                }
            }
        }
    }

    #[test]
    fn test_playout_controller_prefill_drift_and_overflow() {
        let mut ctrl = PlaybackPlayoutController::new();
        for _ in 0..3 {
            ctrl.push_frame(constant_stereo_frame(100));
            assert!(!ctrl.is_primed());
            assert!(ctrl.pop_playout_frame(false).is_none());
        }
        ctrl.push_frame(constant_stereo_frame(100));
        assert!(ctrl.is_primed());
        let first = ctrl.pop_playout_frame(false).unwrap();
        assert_eq!(first.len(), OPUS_FRAME_PCM_SAMPLES);

        // Drain initial prefill down to empty.
        while ctrl.pop_playout_frame(false).is_some() {}
        assert!(ctrl.is_empty());

        // Sustained low queue (rem <= 1) for 25 frames triggers stretching.
        let mut saw_stretch = false;
        for _ in 0..25 {
            ctrl.push_frame(constant_stereo_frame(200));
            let frame = ctrl.pop_playout_frame(false).unwrap();
            if frame.len() == (OPUS_FRAME_SAMPLES_PER_CH + 1) * OPUS_CHANNELS {
                saw_stretch = true;
            }
        }
        assert!(saw_stretch);
        assert!(ctrl.stats().drift_stretch_frames > 0);

        // Raising queue back to rem >= PLAYBACK_RELEASE_LOW_FRAMES restores normal frame length.
        for _ in 0..4 {
            ctrl.push_frame(constant_stereo_frame(200));
        }
        let recovered_from_low = ctrl.pop_playout_frame(false).unwrap();
        assert_eq!(recovered_from_low.len(), OPUS_FRAME_PCM_SAMPLES);

        // Fill queue to rem >= PLAYBACK_HIGH_WATER_FRAMES (7) and keep pushing 1 / popping 1 for 25 frames.
        while ctrl.len() < 7 {
            ctrl.push_frame(constant_stereo_frame(300));
        }
        let mut saw_shrink = false;
        for _ in 0..25 {
            ctrl.push_frame(constant_stereo_frame(300)); // len == 8 -> rem == 7 after pop
            let frame = ctrl.pop_playout_frame(false).unwrap();
            if frame.len() == (OPUS_FRAME_SAMPLES_PER_CH - 1) * OPUS_CHANNELS {
                saw_shrink = true;
            }
        }
        assert!(saw_shrink);
        assert!(ctrl.stats().drift_shrink_frames > 0);

        // Draining down to rem <= PLAYBACK_RELEASE_HIGH_FRAMES (5) restores normal frame length.
        let _ = ctrl.pop_playout_frame(false).unwrap(); // rem == 6
        let recovered_from_high = ctrl.pop_playout_frame(false).unwrap(); // rem == 5
        assert_eq!(recovered_from_high.len(), OPUS_FRAME_PCM_SAMPLES);

        // Drain completely, then simulate a 16-frame burst where first frames are +1000 and latter are -1000.
        while ctrl.pop_playout_frame(false).is_some() {}
        for _ in 0..12 {
            ctrl.push_frame(constant_stereo_frame(1000));
        }
        for _ in 0..4 {
            ctrl.push_frame(constant_stereo_frame(-1000));
        }
        assert_eq!(ctrl.len(), 16);

        let spliced = ctrl.pop_playout_frame(false).unwrap();
        assert!(ctrl.stats().overflow_skips > 0);
        assert_eq!(ctrl.len(), PLAYBACK_PREFILL_FRAMES - 1);
        assert_eq!(spliced[0], 1000);
        assert_eq!(spliced[1], 1000);
        assert_eq!(
            spliced[PLAYBACK_CROSSFADE_SAMPLES_PER_CH * OPUS_CHANNELS],
            -1000
        );
    }

    #[tokio::test]
    async fn test_drop_oldest_queue_prefers_latest_and_closes_cleanly() {
        let q = DropOldestQueue::new(3);
        assert_eq!(q.push_drop_oldest(1), Ok(false));
        assert_eq!(q.push_drop_oldest(2), Ok(false));
        assert_eq!(q.push_drop_oldest(3), Ok(false));
        // Pushing 4 and 5 evicts 1 and 2, keeping [3, 4, 5].
        assert_eq!(q.push_drop_oldest(4), Ok(true));
        assert_eq!(q.push_drop_oldest(5), Ok(true));

        assert_eq!(q.pop().await, Some(3));
        assert_eq!(q.pop().await, Some(4));
        assert_eq!(q.pop().await, Some(5));

        let q_wake = Arc::clone(&q);
        let waiter = tokio::spawn(async move { q_wake.pop().await });
        tokio::task::yield_now().await;
        q.close();
        assert_eq!(waiter.await.unwrap(), None);
        assert_eq!(q.push_drop_oldest(6), Err(6));
    }

    #[test]
    fn test_pcm_sink_close_guard_unblocks_blocking_pop() {
        let q = DropOldestQueue::new(4);
        let q_worker = Arc::clone(&q);
        let blocker = thread::spawn(move || q_worker.blocking_pop());
        {
            let guard = PcmSinkCloseGuard(PcmSink::DropOldest(Arc::clone(&q)));
            assert_eq!(guard.0.push_nonblocking(vec![1, 2]), Ok(false));
        }
        // Dropping guard closes the queue even after draining the single item.
        assert_eq!(blocker.join().unwrap(), Some(vec![1, 2]));
        assert_eq!(q.blocking_pop(), None);
        assert!(q.is_closed());
    }

    #[test]
    fn test_load_null_sink_reports_missing_pactl_without_retrying() {
        let err = load_null_sink_with_bin(
            "/nonexistent/qwp-missing-pactl-bin",
            "qwp_sink_test",
            "QuicWaypipeSink",
        )
        .unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("command not found on remote host"),
            "unexpected missing pactl error: {msg}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_load_null_sink_adds_daemon_hint_on_connection_refused() {
        use std::os::unix::fs::PermissionsExt;
        use std::time::{SystemTime, UNIX_EPOCH};
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("qwp-pactl-test-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mock_pactl = dir.join("mock-pactl.sh");
        std::fs::write(
            &mock_pactl,
            "#!/bin/sh\necho 'Connection failure: Connection refused' >&2\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&mock_pactl, std::fs::Permissions::from_mode(0o755)).unwrap();

        let err = load_null_sink_with_bin(
            mock_pactl.to_str().unwrap(),
            "qwp_sink_test",
            "QuicWaypipeSink",
        )
        .unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("ensure PulseAudio or PipeWire-Pulse daemon is running"),
            "unexpected connection-refused pactl error: {msg}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
