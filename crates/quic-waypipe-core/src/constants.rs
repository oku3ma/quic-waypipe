/// QUIC stream priority for session control messages (highest priority).
pub const CONTROL_STREAM_PRIORITY: i32 = 120;

/// QUIC stream priority for Client -> Server Ordered Core (input events, acks, buffer releases).
pub const INPUT_CORE_PRIORITY: i32 = 100;

/// QUIC stream priority for audio streams (below control/input 100, above display core 60 & pipe 10).
pub const AUDIO_STREAM_PRIORITY: i32 = 90;

/// QUIC stream priority for Server -> Client Ordered Core (display commits, buffers, video).
pub const DISPLAY_CORE_PRIORITY: i32 = 60;

/// QUIC stream priority for async bulk pipe transfers (`PipeTransfer` / `PipeShutdown*`).
pub const PIPE_BULK_PRIORITY: i32 = 10;

/// Minimum connection-level send window floor (384 KiB: 256 KiB control/audio headroom + 128 KiB pipeline).
pub const MIN_SEND_WINDOW_BYTES: u64 = 384 * 1024;

/// Reserved send-window headroom (256 KiB) kept above raw BDP so control, input, and audio are not starved.
pub const CONTROL_AUDIO_HEADROOM_BYTES: u64 = 256 * 1024;

/// Minimum connection-level receive window floor (2 MiB) to prevent multi-stream starvation.
pub const MIN_RECEIVE_WINDOW_BYTES: u64 = 2 * 1024 * 1024;

/// Default WAN connection-level send window (2 MiB).
pub const DEFAULT_SEND_WINDOW_BYTES: u64 = 2 * 1024 * 1024;

/// Default WAN connection-level receive window (12 MiB).
pub const DEFAULT_RECEIVE_WINDOW_BYTES: u64 = 12 * 1024 * 1024;

/// Default bulk offload threshold (256 KiB).
pub const DEFAULT_BULK_THRESHOLD_KB: usize = 256;

/// Default Opus audio target bitrate (96 kbps).
pub const DEFAULT_AUDIO_BITRATE_KBPS: u32 = 96;

/// Unreliable QUIC datagram send/receive buffer cap (64 KiB) to prevent stale Opus audio queuing.
pub const OPUS_DATAGRAM_BUF_BYTES: usize = 64 * 1024;

/// Default QUIC stream priorities per lane (`[Lane0Control, Lane1Buffer, Lane2Bulk, Lane3Video]`).
pub const DEFAULT_LANE_PRIORITIES: [i32; 4] = [100, 50, 10, 40];
