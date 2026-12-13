use std::fmt;
use std::io;

use anyhow::{bail, Context, Result};
use bytes::Bytes;
use quinn::{RecvStream, SendStream};
use serde::{Deserialize, Serialize};

use crate::config::MAX_REMOTE_ICON_BYTES;
use crate::constants::{
    AUDIO_STREAM_PRIORITY, DEFAULT_AUDIO_BITRATE_KBPS, DEFAULT_BULK_THRESHOLD_KB,
    DEFAULT_LANE_PRIORITIES, DEFAULT_RECEIVE_WINDOW_BYTES, DEFAULT_SEND_WINDOW_BYTES,
};
use crate::profile::{CongestionAlgorithm, ProfilePreset};

const MAX_CONTROL_MSG_LEN: usize = 4 * 1024 * 1024;
const CONTROL_READER_RETAIN_CAP: usize = 64 * 1024;

const _: () = assert!(MAX_CONTROL_MSG_LEN > MAX_REMOTE_ICON_BYTES.div_ceil(3) * 4);

const BASE64_TABLE: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Encode raw bytes into standard RFC 4648 Base64.
pub fn encode_base64(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;

        out.push(BASE64_TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(BASE64_TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(BASE64_TABLE[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(BASE64_TABLE[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Decode standard RFC 4648 Base64 (ignoring ASCII whitespace) into raw bytes.
pub fn decode_base64(input: &str) -> Result<Vec<u8>> {
    fn decode_char(b: u8) -> Result<u8> {
        match b {
            b'A'..=b'Z' => Ok(b - b'A'),
            b'a'..=b'z' => Ok(b - b'a' + 26),
            b'0'..=b'9' => Ok(b - b'0' + 52),
            b'+' => Ok(62),
            b'/' => Ok(63),
            _ => bail!("invalid base64 character '{}'", b as char),
        }
    }

    let mut bytes = input.bytes().filter(|b| !b.is_ascii_whitespace());
    let mut out = Vec::with_capacity((input.len() / 4) * 3);
    let mut seen_padding = false;

    while let Some(c0) = bytes.next() {
        let (Some(c1), Some(c2), Some(c3)) = (bytes.next(), bytes.next(), bytes.next()) else {
            bail!("invalid base64 length");
        };
        if seen_padding {
            bail!("unexpected '=' padding before end of base64 stream");
        }

        let chunk = [c0, c1, c2, c3];
        let pad_count = chunk.iter().filter(|&&b| b == b'=').count();
        if pad_count > 2 {
            bail!("too many '=' padding characters in base64");
        }
        if pad_count == 1 && c3 != b'=' {
            bail!("invalid base64 padding position");
        }
        if pad_count == 2 && (c2 != b'=' || c3 != b'=') {
            bail!("invalid base64 padding position");
        }
        if pad_count > 0 {
            seen_padding = true;
        }

        let v0 = decode_char(c0)? as u32;
        let v1 = decode_char(c1)? as u32;
        let v2 = if c2 == b'=' {
            0
        } else {
            decode_char(c2)? as u32
        };
        let v3 = if c3 == b'=' {
            0
        } else {
            decode_char(c3)? as u32
        };

        if pad_count == 1 && (v2 & 0x03) != 0 {
            bail!("non-zero trailing bits in base64 padding");
        }
        if pad_count == 2 && (v1 & 0x0f) != 0 {
            bail!("non-zero trailing bits in base64 padding");
        }

        let triple = (v0 << 18) | (v1 << 12) | (v2 << 6) | v3;
        out.push(((triple >> 16) & 0xff) as u8);
        if c2 != b'=' {
            out.push(((triple >> 8) & 0xff) as u8);
        }
        if c3 != b'=' {
            out.push((triple & 0xff) as u8);
        }
    }
    Ok(out)
}

fn default_bulk_threshold_kb() -> usize {
    DEFAULT_BULK_THRESHOLD_KB
}

fn default_audio_bitrate_kbps() -> u32 {
    DEFAULT_AUDIO_BITRATE_KBPS
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum AudioMode {
    #[default]
    None,
    Pulse,
    Opus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BridgeMode {
    SingleStream,
    MultiStream,
}

/// Hot-swappable runtime parameters shared and synchronized between client and server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RuntimeParams {
    pub bulk_threshold_kb: usize,
    pub lane_priorities: [i32; 4],
    pub send_window_bytes: u64,
    pub receive_window_bytes: u64,
    pub audio_bitrate_kbps: u32,
    pub audio_fec_loss_perc: i32,
    pub audio_dtx: bool,
    pub audio_priority: i32,
}

impl Default for RuntimeParams {
    fn default() -> Self {
        Self {
            bulk_threshold_kb: DEFAULT_BULK_THRESHOLD_KB,
            lane_priorities: DEFAULT_LANE_PRIORITIES,
            send_window_bytes: DEFAULT_SEND_WINDOW_BYTES,
            receive_window_bytes: DEFAULT_RECEIVE_WINDOW_BYTES,
            audio_bitrate_kbps: DEFAULT_AUDIO_BITRATE_KBPS,
            audio_fec_loss_perc: 0,
            audio_dtx: false,
            audio_priority: AUDIO_STREAM_PRIORITY,
        }
    }
}

impl RuntimeParams {
    /// Resolve [`RuntimeParams`] from `init`, preferring `init.runtime_params` when present
    /// and otherwise falling back to legacy `SessionInit` fields with `DEFAULT_*` transport values.
    pub fn from_session_init(init: &SessionInit) -> Self {
        if let Some(params) = &init.runtime_params {
            return params.clone();
        }
        Self {
            bulk_threshold_kb: init.bulk_threshold_kb,
            lane_priorities: DEFAULT_LANE_PRIORITIES,
            send_window_bytes: DEFAULT_SEND_WINDOW_BYTES,
            receive_window_bytes: DEFAULT_RECEIVE_WINDOW_BYTES,
            audio_bitrate_kbps: init.audio_bitrate_kbps,
            audio_fec_loss_perc: init.audio_fec_loss_perc,
            audio_dtx: init.audio_dtx,
            audio_priority: AUDIO_STREAM_PRIORITY,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct SessionInit {
    pub command: Vec<String>,
    pub compress: String,
    pub no_gpu: bool,
    pub video: Option<String>,
    pub display: Option<String>,
    pub mode: BridgeMode,
    /// Legacy fallback used when [`Self::runtime_params`] is `None`.
    #[serde(default = "default_bulk_threshold_kb")]
    pub bulk_threshold_kb: usize,
    #[serde(default)]
    pub audio: AudioMode,
    #[serde(default)]
    pub audio_mic: bool,
    /// Legacy fallback used when [`Self::runtime_params`] is `None`.
    #[serde(default = "default_audio_bitrate_kbps")]
    pub audio_bitrate_kbps: u32,
    #[serde(default)]
    pub pulse_cookie: Option<Vec<u8>>,
    #[serde(default)]
    pub threads: Option<u32>,
    /// Legacy fallback used when [`Self::runtime_params`] is `None`.
    #[serde(default)]
    pub audio_fec_loss_perc: i32,
    /// Legacy fallback used when [`Self::runtime_params`] is `None`.
    #[serde(default)]
    pub audio_dtx: bool,
    /// Authoritative initial runtime parameters (supersedes top-level legacy duplicates when `Some`).
    #[serde(default)]
    pub runtime_params: Option<RuntimeParams>,
    #[serde(default)]
    pub xwayland: bool,
    #[serde(default)]
    pub waypipe_debug: bool,
    #[serde(default)]
    pub video_explicit: bool,
    #[serde(default)]
    pub forward_remote_logs: bool,
}

impl fmt::Debug for SessionInit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        struct RedactedBytes<'a>(&'a [u8]);
        impl fmt::Debug for RedactedBytes<'_> {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "<redacted; {} bytes>", self.0.len())
            }
        }

        f.debug_struct("SessionInit")
            .field("command", &self.command)
            .field("compress", &self.compress)
            .field("no_gpu", &self.no_gpu)
            .field("video", &self.video)
            .field("display", &self.display)
            .field("mode", &self.mode)
            .field("bulk_threshold_kb", &self.bulk_threshold_kb)
            .field("audio", &self.audio)
            .field("audio_mic", &self.audio_mic)
            .field("audio_bitrate_kbps", &self.audio_bitrate_kbps)
            .field(
                "pulse_cookie",
                &self.pulse_cookie.as_deref().map(RedactedBytes),
            )
            .field("threads", &self.threads)
            .field("audio_fec_loss_perc", &self.audio_fec_loss_perc)
            .field("audio_dtx", &self.audio_dtx)
            .field("runtime_params", &self.runtime_params)
            .field("xwayland", &self.xwayland)
            .field("waypipe_debug", &self.waypipe_debug)
            .field("video_explicit", &self.video_explicit)
            .field("forward_remote_logs", &self.forward_remote_logs)
            .finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoErrorSide {
    Server,
    Client,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteLogLevel {
    Warn,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoErrorKind {
    HwUnsupported,
    ImageSizeTooSmall,
    FormatNotSupported,
    CodecInitFailed,
    RuntimeFailed,
}

/// Metadata describing a `.desktop` application discovered on the remote server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteDesktopApp {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub generic_name: Option<String>,
    #[serde(default)]
    pub comment: Option<String>,
    pub exec: String,
    pub command_args: Vec<String>,
    #[serde(default)]
    pub icon: Option<String>,
    #[serde(default)]
    pub categories: Vec<String>,
    #[serde(default)]
    pub terminal: bool,
    #[serde(default)]
    pub startup_wm_class: Option<String>,
}

/// Icon binary payload transferred from the remote host for a `.desktop` entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteAppIcon {
    pub extension: String,
    pub data_base64: String,
}

impl RemoteAppIcon {
    /// Construct a `RemoteAppIcon` by Base64-encoding raw image bytes.
    pub fn from_bytes(extension: impl Into<String>, bytes: &[u8]) -> Self {
        Self {
            extension: extension.into(),
            data_base64: encode_base64(bytes),
        }
    }

    /// Decode the Base64 image payload back into raw bytes.
    pub fn decode_bytes(&self) -> Result<Vec<u8>> {
        decode_base64(&self.data_base64)
    }
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ControlMsg {
    ConfigureServerTransport {
        profile: ProfilePreset,
        congestion: CongestionAlgorithm,
        #[serde(default = "default_true")]
        force_reset_sessions: bool,
    },
    ConfigureServerTransportAck {
        reconnect_required: bool,
        applied_profile: ProfilePreset,
        applied_congestion: CongestionAlgorithm,
        #[serde(default)]
        reset_sessions_count: usize,
        #[serde(default)]
        confirmation_required: bool,
        #[serde(default)]
        active_sessions_count: usize,
        #[serde(default)]
        active_session_labels: Vec<String>,
    },
    GetActiveSessionsRequest,
    GetActiveSessionsResponse {
        count: usize,
        #[serde(default)]
        labels: Vec<String>,
    },
    Init(Box<SessionInit>),
    Ready {
        session_id: String,
        wayland_display: String,
    },
    Error {
        message: String,
    },
    SessionExit {
        code: i32,
    },
    Ping(u64),
    Pong(u64),
    ListAppsRequest,
    ListAppsResponse {
        apps: Vec<RemoteDesktopApp>,
    },
    FetchAppIconRequest {
        app_id: String,
    },
    FetchAppIconResponse {
        icon: Option<RemoteAppIcon>,
    },
    VideoInactiveDetected {
        buffer_bytes: u64,
    },
    VideoErrorDetected {
        side: VideoErrorSide,
        kind: VideoErrorKind,
        detail: String,
    },
    RemoteLog {
        level: RemoteLogLevel,
        source: String,
        message: String,
    },
}

struct LimitedVecWriter<'a> {
    buf: &'a mut Vec<u8>,
    header_len: usize,
    max_payload_len: usize,
}

impl io::Write for LimitedVecWriter<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let current_payload = self.buf.len().saturating_sub(self.header_len);
        if current_payload
            .checked_add(data.len())
            .is_none_or(|total| total > self.max_payload_len)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "ControlMsg size exceeds maximum {} bytes",
                    self.max_payload_len
                ),
            ));
        }
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Write a length-prefixed JSON control message onto a QUIC `SendStream` in a single chunk.
///
/// **NOT cancel-safe**: do not call directly inside a `tokio::select!` branch where dropping the
/// future mid-write could leave a partial frame on the stream. Send messages through a dedicated
/// writer task/channel instead.
pub async fn write_control_msg(send: &mut SendStream, msg: &ControlMsg) -> Result<()> {
    let mut buf = Vec::with_capacity(256);
    buf.extend_from_slice(&[0u8; 4]);
    {
        let mut writer = LimitedVecWriter {
            buf: &mut buf,
            header_len: 4,
            max_payload_len: MAX_CONTROL_MSG_LEN,
        };
        serde_json::to_writer(&mut writer, msg).context("failed to serialize ControlMsg")?;
    }
    let payload_len = buf.len() - 4;
    let payload_len_u32 = u32::try_from(payload_len).context("ControlMsg length exceeds u32::MAX")?;
    buf[0..4].copy_from_slice(&payload_len_u32.to_be_bytes());
    send.write_chunk(Bytes::from(buf))
        .await
        .context("failed to write ControlMsg frame")?;
    Ok(())
}

/// Cancel-safe reader for length-prefixed JSON control messages inside `tokio::select!` loops.
///
/// Each instance must be bound to a single dedicated [`RecvStream`]: partial frame state is
/// retained across cancellations so the next [`Self::read_next`] call on the same stream resumes
/// cleanly, whereas switching streams mid-frame would mix bytes from different streams.
pub struct ControlMsgReader {
    len_buf: [u8; 4],
    len_filled: usize,
    payload: Vec<u8>,
    payload_filled: usize,
}

impl Default for ControlMsgReader {
    fn default() -> Self {
        Self::new()
    }
}

impl ControlMsgReader {
    pub fn new() -> Self {
        Self {
            len_buf: [0u8; 4],
            len_filled: 0,
            payload: Vec::new(),
            payload_filled: 0,
        }
    }

    fn reset(&mut self) {
        self.len_filled = 0;
        self.payload_filled = 0;
        self.payload.clear();
        if self.payload.capacity() > CONTROL_READER_RETAIN_CAP {
            self.payload = Vec::new();
        }
    }

    async fn read_next_inner(&mut self, recv: &mut RecvStream) -> Result<Option<ControlMsg>> {
        while self.len_filled < 4 {
            let n = tokio::io::AsyncReadExt::read(recv, &mut self.len_buf[self.len_filled..])
                .await
                .context("failed to read ControlMsg length prefix")?;
            if n == 0 {
                if self.len_filled == 0 {
                    return Ok(None);
                }
                bail!(
                    "unexpected EOF inside ControlMsg length prefix ({} bytes read)",
                    self.len_filled
                );
            }
            self.len_filled += n;
        }
        let len = u32::from_be_bytes(self.len_buf) as usize;
        if len == 0 || len > MAX_CONTROL_MSG_LEN {
            bail!("invalid ControlMsg length {len}");
        }
        if self.payload.len() != len {
            self.payload.resize(len, 0);
            self.payload_filled = 0;
        }
        while self.payload_filled < len {
            let n = tokio::io::AsyncReadExt::read(recv, &mut self.payload[self.payload_filled..])
                .await
                .context("failed to read ControlMsg payload")?;
            if n == 0 {
                bail!(
                    "unexpected EOF inside ControlMsg payload ({}/{} bytes read)",
                    self.payload_filled,
                    len
                );
            }
            self.payload_filled += n;
        }
        let msg = serde_json::from_slice(&self.payload)
            .context("failed to deserialize ControlMsg")?;
        Ok(Some(msg))
    }

    pub async fn read_next(&mut self, recv: &mut RecvStream) -> Result<Option<ControlMsg>> {
        let res = self.read_next_inner(recv).await;
        self.reset();
        res
    }
}

/// Read one length-prefixed JSON control message from a QUIC `RecvStream`.
///
/// **NOT cancel-safe**: do not call inside `tokio::select!` branches where partial reads may be
/// dropped across iterations. Use [`ControlMsgReader`] in `select!` loops; use this helper only
/// for sequential handshakes or one-shot RPCs.
pub async fn read_control_msg(recv: &mut RecvStream) -> Result<Option<ControlMsg>> {
    ControlMsgReader::new().read_next(recv).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_base64_roundtrip_and_validation() {
        assert_eq!(encode_base64(b""), "");
        assert_eq!(decode_base64("").unwrap(), b"");

        for sample in [
            b"a".as_slice(),
            b"ab".as_slice(),
            b"abc".as_slice(),
            b"abcd".as_slice(),
            b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\xff\xfe\x01".as_slice(),
        ] {
            let encoded = encode_base64(sample);
            let decoded = decode_base64(&encoded).unwrap();
            assert_eq!(decoded.as_slice(), sample);
        }

        // Standard RFC 4648 test vectors
        assert_eq!(encode_base64(b"f"), "Zg==");
        assert_eq!(encode_base64(b"fo"), "Zm8=");
        assert_eq!(encode_base64(b"foo"), "Zm9v");
        assert_eq!(encode_base64(b"foobar"), "Zm9vYmFy");

        // Whitespace is ignored cleanly
        assert_eq!(decode_base64("Zm9v\nYmFy ").unwrap(), b"foobar");

        // Invalid inputs (including non-zero padding bits) are rejected
        assert!(decode_base64("abc").is_err());
        assert!(decode_base64("ab=c").is_err());
        assert!(decode_base64("Zg==Zg==").is_err());
        assert!(decode_base64("a*cd").is_err());
        assert!(decode_base64("====").is_err());
        assert!(decode_base64("Zh==").is_err());
        assert!(decode_base64("Zm9=").is_err());

        let icon = RemoteAppIcon::from_bytes("png", b"\x89PNG\r\n\x1a\n");
        assert_eq!(icon.extension, "png");
        assert_eq!(icon.decode_bytes().unwrap(), b"\x89PNG\r\n\x1a\n");
    }

    #[test]
    fn test_init_boxed_json_roundtrip_and_limits() {
        let init = SessionInit {
            command: vec!["xterm".to_string()],
            compress: "zstd=1".to_string(),
            no_gpu: false,
            video: None,
            display: None,
            mode: BridgeMode::MultiStream,
            bulk_threshold_kb: DEFAULT_BULK_THRESHOLD_KB,
            audio: AudioMode::None,
            audio_mic: false,
            audio_bitrate_kbps: DEFAULT_AUDIO_BITRATE_KBPS,
            pulse_cookie: None,
            threads: None,
            audio_fec_loss_perc: 0,
            audio_dtx: false,
            runtime_params: None,
            xwayland: true,
            waypipe_debug: false,
            video_explicit: false,
            forward_remote_logs: false,
        };
        let params = RuntimeParams::from_session_init(&init);
        assert_eq!(params.send_window_bytes, DEFAULT_SEND_WINDOW_BYTES);
        assert_eq!(params.receive_window_bytes, DEFAULT_RECEIVE_WINDOW_BYTES);

        let msg = ControlMsg::Init(Box::new(init));
        let json = serde_json::to_string(&msg).unwrap();
        assert!(json.starts_with("{\"Init\":{"));
        let decoded: ControlMsg = serde_json::from_str(&json).unwrap();
        assert!(matches!(decoded, ControlMsg::Init(_)));

        let mut buf = vec![0u8; 4];
        {
            let mut writer = LimitedVecWriter {
                buf: &mut buf,
                header_len: 4,
                max_payload_len: 16,
            };
            let err = serde_json::to_writer(&mut writer, &msg).unwrap_err();
            assert_eq!(err.io_error_kind(), Some(io::ErrorKind::InvalidData));
        }
        assert!(buf.len() <= 20);
    }

    #[test]
    fn test_control_msg_reader_reset_shrinks_large_buffers() {
        let mut reader = ControlMsgReader::new();
        reader.len_filled = 4;
        reader.payload = vec![0u8; 1024];
        reader.payload_filled = 512;
        reader.reset();
        assert_eq!(reader.len_filled, 0);
        assert_eq!(reader.payload_filled, 0);
        assert!(reader.payload.is_empty());
        assert!(reader.payload.capacity() >= 1024);

        reader.payload = vec![0u8; CONTROL_READER_RETAIN_CAP + 1];
        reader.payload_filled = 42;
        reader.reset();
        assert_eq!(reader.len_filled, 0);
        assert_eq!(reader.payload_filled, 0);
        assert_eq!(reader.payload.capacity(), 0);
    }

    #[test]
    fn test_configure_server_transport_json_roundtrip() {
        let req = ControlMsg::ConfigureServerTransport {
            profile: ProfilePreset::Lan,
            congestion: CongestionAlgorithm::Cubic,
            force_reset_sessions: false,
        };
        let req_json = serde_json::to_string(&req).unwrap();
        let req_dec: ControlMsg = serde_json::from_str(&req_json).unwrap();
        assert!(matches!(
            req_dec,
            ControlMsg::ConfigureServerTransport {
                profile: ProfilePreset::Lan,
                congestion: CongestionAlgorithm::Cubic,
                force_reset_sessions: false,
            }
        ));

        let legacy_req_json =
            r#"{"ConfigureServerTransport":{"profile":"lan","congestion":"cubic"}}"#;
        let legacy_req_dec: ControlMsg = serde_json::from_str(legacy_req_json).unwrap();
        assert!(matches!(
            legacy_req_dec,
            ControlMsg::ConfigureServerTransport {
                profile: ProfilePreset::Lan,
                congestion: CongestionAlgorithm::Cubic,
                force_reset_sessions: true,
            }
        ));

        let ack_json = r#"{"ConfigureServerTransportAck":{"reconnect_required":true,"applied_profile":"lan","applied_congestion":"cubic"}}"#;
        let ack_dec: ControlMsg = serde_json::from_str(ack_json).unwrap();
        assert!(matches!(
            ack_dec,
            ControlMsg::ConfigureServerTransportAck {
                reconnect_required: true,
                applied_profile: ProfilePreset::Lan,
                applied_congestion: CongestionAlgorithm::Cubic,
                reset_sessions_count: 0,
                confirmation_required: false,
                active_sessions_count: 0,
                ref active_session_labels,
            } if active_session_labels.is_empty()
        ));

        let ack_confirm = ControlMsg::ConfigureServerTransportAck {
            reconnect_required: false,
            applied_profile: ProfilePreset::Wan,
            applied_congestion: CongestionAlgorithm::Bbr,
            reset_sessions_count: 0,
            confirmation_required: true,
            active_sessions_count: 2,
            active_session_labels: vec!["firefox".to_string(), "xterm".to_string()],
        };
        let ack_confirm_json = serde_json::to_string(&ack_confirm).unwrap();
        let ack_confirm_dec: ControlMsg = serde_json::from_str(&ack_confirm_json).unwrap();
        assert!(matches!(
            ack_confirm_dec,
            ControlMsg::ConfigureServerTransportAck {
                reconnect_required: false,
                applied_profile: ProfilePreset::Wan,
                applied_congestion: CongestionAlgorithm::Bbr,
                reset_sessions_count: 0,
                confirmation_required: true,
                active_sessions_count: 2,
                ref active_session_labels,
            } if active_session_labels == &vec!["firefox".to_string(), "xterm".to_string()]
        ));

        let active_req_json = serde_json::to_string(&ControlMsg::GetActiveSessionsRequest).unwrap();
        let active_req_dec: ControlMsg = serde_json::from_str(&active_req_json).unwrap();
        assert!(matches!(active_req_dec, ControlMsg::GetActiveSessionsRequest));

        let active_resp = ControlMsg::GetActiveSessionsResponse {
            count: 1,
            labels: vec!["xterm".to_string()],
        };
        let active_resp_json = serde_json::to_string(&active_resp).unwrap();
        let active_resp_dec: ControlMsg = serde_json::from_str(&active_resp_json).unwrap();
        assert!(matches!(
            active_resp_dec,
            ControlMsg::GetActiveSessionsResponse { count: 1, ref labels }
                if labels == &vec!["xterm".to_string()]
        ));
    }

    #[test]
    fn test_video_inactive_detected_json_roundtrip() {
        let msg = ControlMsg::VideoInactiveDetected {
            buffer_bytes: 9 * 1024 * 1024,
        };
        let json = serde_json::to_string(&msg).unwrap();
        let decoded: ControlMsg = serde_json::from_str(&json).unwrap();
        assert!(matches!(
            decoded,
            ControlMsg::VideoInactiveDetected { buffer_bytes } if buffer_bytes == 9 * 1024 * 1024
        ));
    }

    #[test]
    fn test_video_error_detected_json_roundtrip() {
        let msg = ControlMsg::VideoErrorDetected {
            side: VideoErrorSide::Server,
            kind: VideoErrorKind::ImageSizeTooSmall,
            detail: "Stream image size 64x64 is too small (< 128x128)".to_string(),
        };
        let json = serde_json::to_string(&msg).unwrap();
        let decoded: ControlMsg = serde_json::from_str(&json).unwrap();
        assert!(matches!(
            decoded,
            ControlMsg::VideoErrorDetected {
                side: VideoErrorSide::Server,
                kind: VideoErrorKind::ImageSizeTooSmall,
                ref detail,
            } if detail.contains("128x128")
        ));
    }

    #[test]
    fn test_session_init_debug_redacts_pulse_cookie() {
        let secret_cookie = vec![0xDE, 0xAD, 0xBE, 0xEF, 0x42, 0x99];
        let mut init = SessionInit {
            command: vec!["xterm".to_string()],
            compress: "zstd=1".to_string(),
            no_gpu: false,
            video: None,
            display: None,
            mode: BridgeMode::MultiStream,
            bulk_threshold_kb: DEFAULT_BULK_THRESHOLD_KB,
            audio: AudioMode::Pulse,
            audio_mic: false,
            audio_bitrate_kbps: DEFAULT_AUDIO_BITRATE_KBPS,
            pulse_cookie: Some(secret_cookie),
            threads: None,
            audio_fec_loss_perc: 0,
            audio_dtx: false,
            runtime_params: None,
            xwayland: true,
            waypipe_debug: false,
            video_explicit: false,
            forward_remote_logs: false,
        };

        let dbg_init = format!("{init:?}");
        assert!(dbg_init.contains("<redacted; 6 bytes>"));
        assert!(!dbg_init.contains("222"));
        assert!(!dbg_init.contains("173"));
        assert!(!dbg_init.contains("239"));

        let dbg_msg = format!("{:?}", ControlMsg::Init(Box::new(init.clone())));
        assert!(dbg_msg.contains("<redacted; 6 bytes>"));
        assert!(!dbg_msg.contains("222"));

        init.pulse_cookie = None;
        let dbg_none = format!("{init:?}");
        assert!(dbg_none.contains("pulse_cookie: None"));
    }

    #[test]
    fn test_runtime_params_from_session_init_prefers_explicit_runtime_params() {
        let explicit = RuntimeParams {
            bulk_threshold_kb: 512,
            lane_priorities: [110, 60, 20, 50],
            send_window_bytes: 4 * 1024 * 1024,
            receive_window_bytes: 16 * 1024 * 1024,
            audio_bitrate_kbps: 128,
            audio_fec_loss_perc: 10,
            audio_dtx: true,
            audio_priority: 95,
        };
        let init = SessionInit {
            command: vec!["xterm".to_string()],
            compress: "none".to_string(),
            no_gpu: false,
            video: None,
            display: None,
            mode: BridgeMode::MultiStream,
            bulk_threshold_kb: 64,
            audio: AudioMode::Opus,
            audio_mic: false,
            audio_bitrate_kbps: 32,
            pulse_cookie: None,
            threads: None,
            audio_fec_loss_perc: 0,
            audio_dtx: false,
            runtime_params: Some(explicit.clone()),
            xwayland: false,
            waypipe_debug: false,
            video_explicit: false,
            forward_remote_logs: false,
        };

        assert_eq!(RuntimeParams::from_session_init(&init), explicit);
    }

    #[test]
    fn test_runtime_params_serde_uses_defaults_for_missing_fields() {
        let parsed: RuntimeParams = serde_json::from_str("{}").unwrap();
        assert_eq!(parsed, RuntimeParams::default());

        let partial: RuntimeParams =
            serde_json::from_str(r#"{"bulk_threshold_kb":128}"#).unwrap();
        assert_eq!(partial.bulk_threshold_kb, 128);
        assert_eq!(partial.send_window_bytes, DEFAULT_SEND_WINDOW_BYTES);
        assert_eq!(partial.receive_window_bytes, DEFAULT_RECEIVE_WINDOW_BYTES);
        assert_eq!(partial.audio_bitrate_kbps, DEFAULT_AUDIO_BITRATE_KBPS);
    }

    #[test]
    fn test_remote_log_roundtrip_and_session_init_forward_logs_default() {
        for level in [RemoteLogLevel::Warn, RemoteLogLevel::Error] {
            let msg = ControlMsg::RemoteLog {
                level,
                source: "bench".to_string(),
                message: "DMABUF fallback to SHM".to_string(),
            };
            let json = serde_json::to_string(&msg).unwrap();
            let decoded: ControlMsg = serde_json::from_str(&json).unwrap();
            assert!(matches!(
                decoded,
                ControlMsg::RemoteLog {
                    level: l,
                    ref source,
                    ref message,
                } if l == level && source == "bench" && message == "DMABUF fallback to SHM"
            ));
        }

        let legacy_init_json = r#"{
            "command": ["xterm"],
            "compress": "lz4",
            "no_gpu": false,
            "video": null,
            "display": null,
            "mode": "MultiStream"
        }"#;
        let parsed: SessionInit = serde_json::from_str(legacy_init_json).unwrap();
        assert!(!parsed.forward_remote_logs);
    }
}
