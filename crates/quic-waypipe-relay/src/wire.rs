use std::io;

use bytes::{BufMut, Bytes, BytesMut};
use tokio::io::AsyncRead;

pub use quic_waypipe_core::constants::DEFAULT_LANE_PRIORITIES;
pub use quic_waypipe_core::io_util::read_exact_or_eof;

/// Initial fixed-length connection header sent once by `waypipe server` to `waypipe client`.
pub const SERVER_INIT_HEADER_LEN: usize = 16;

/// Upper bound for a single `waypipe` wire packet (128 MiB) to guard against malformed lengths.
pub const MAX_WMSG_WIRE_LEN: usize = 128 * 1024 * 1024;

/// Default payload size threshold (256 KiB) above which buffer transfers offload to Lane 2 (Bulk).
pub const DEFAULT_BULK_THRESHOLD_BYTES: usize = 256 * 1024;

/// Wire message type tags observed in `waypipe 0.11.3` (wire protocol version 17).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WmsgType {
    Protocol,
    InjectRIDs,
    OpenFile,
    ExtendFile,
    OpenDMABUF,
    BufferFill,
    BufferDiff,
    OpenIRPipe,
    OpenIWPipe,
    OpenRWPipe,
    PipeTransfer,
    PipeShutdownR,
    PipeShutdownW,
    OpenDMAVidSrc,
    OpenDMAVidDst,
    SendDMAVidPacket,
    AckNblocks,
    Restart,
    Close,
    OpenDMAVidSrcV2,
    OpenDMAVidDstV2,
    OpenTimeline,
    SignalTimeline,
    Version,
    Unknown(u8),
}

impl WmsgType {
    pub fn from_tag(tag: u8) -> Self {
        match tag {
            0 => Self::Protocol,
            1 => Self::InjectRIDs,
            2 => Self::OpenFile,
            3 => Self::ExtendFile,
            4 => Self::OpenDMABUF,
            5 => Self::BufferFill,
            6 => Self::BufferDiff,
            7 => Self::OpenIRPipe,
            8 => Self::OpenIWPipe,
            9 => Self::OpenRWPipe,
            10 => Self::PipeTransfer,
            11 => Self::PipeShutdownR,
            12 => Self::PipeShutdownW,
            13 => Self::OpenDMAVidSrc,
            14 => Self::OpenDMAVidDst,
            15 => Self::SendDMAVidPacket,
            16 => Self::AckNblocks,
            17 => Self::Restart,
            18 => Self::Close,
            19 => Self::OpenDMAVidSrcV2,
            20 => Self::OpenDMAVidDstV2,
            21 => Self::OpenTimeline,
            22 => Self::SignalTimeline,
            23 => Self::Version,
            other => Self::Unknown(other),
        }
    }

    pub fn tag(self) -> u8 {
        match self {
            Self::Protocol => 0,
            Self::InjectRIDs => 1,
            Self::OpenFile => 2,
            Self::ExtendFile => 3,
            Self::OpenDMABUF => 4,
            Self::BufferFill => 5,
            Self::BufferDiff => 6,
            Self::OpenIRPipe => 7,
            Self::OpenIWPipe => 8,
            Self::OpenRWPipe => 9,
            Self::PipeTransfer => 10,
            Self::PipeShutdownR => 11,
            Self::PipeShutdownW => 12,
            Self::OpenDMAVidSrc => 13,
            Self::OpenDMAVidDst => 14,
            Self::SendDMAVidPacket => 15,
            Self::AckNblocks => 16,
            Self::Restart => 17,
            Self::Close => 18,
            Self::OpenDMAVidSrcV2 => 19,
            Self::OpenDMAVidDstV2 => 20,
            Self::OpenTimeline => 21,
            Self::SignalTimeline => 22,
            Self::Version => 23,
            Self::Unknown(v) => v,
        }
    }

    /// Return true if this message belongs to the asynchronous pipe data/shutdown lane (`Lane2Bulk`)
    /// that Ordered Core messages may bypass unless a `Close`/`Restart` barrier requires synchronization.
    pub fn is_async_pipe_msg(self) -> bool {
        matches!(
            self,
            Self::PipeTransfer | Self::PipeShutdownR | Self::PipeShutdownW
        )
    }

    /// Return true if this message tears down or resets RIDs and must wait for prior pipe messages.
    pub fn needs_pipe_barrier(self) -> bool {
        matches!(self, Self::Close | Self::Restart | Self::Unknown(_))
    }

    /// Return true if this message opens a pipe RID that subsequent `PipeTransfer`/`PipeShutdown*` depend on.
    pub fn is_pipe_open(self) -> bool {
        matches!(self, Self::OpenIRPipe | Self::OpenIWPipe | Self::OpenRWPipe)
    }

    /// Return true if this message belongs to `waypipe --video` encoded DMABUF streams.
    pub fn is_video_msg(self) -> bool {
        matches!(
            self,
            Self::OpenDMAVidSrc
                | Self::OpenDMAVidDst
                | Self::SendDMAVidPacket
                | Self::OpenDMAVidSrcV2
                | Self::OpenDMAVidDstV2
        )
    }

    /// Return true if this message carries raw/compressed SHM or DMABUF pixel fills/diffs.
    pub fn is_buffer_data_msg(self) -> bool {
        matches!(self, Self::BufferFill | Self::BufferDiff)
    }

    /// Map a wire message type to its Phase 2 QUIC stream lane (Option A: Ordered Core + Async Pipe).
    pub fn lane(self) -> StreamLane {
        if self.is_async_pipe_msg() {
            StreamLane::Lane2Bulk
        } else {
            StreamLane::Lane0Control
        }
    }
}

/// Logical priority lanes used in Phase 2 multi-stream mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamLane {
    Lane0Control = 0,
    Lane1Buffer = 1,
    Lane2Bulk = 2,
    Lane3Video = 3,
}

impl StreamLane {
    /// QUIC stream scheduler priority (higher values are scheduled first).
    pub fn priority(self) -> i32 {
        self.priority_from_table(&DEFAULT_LANE_PRIORITIES)
    }

    /// Look up stream priority from a configurable 4-lane priority table.
    pub fn priority_from_table(self, table: &[i32; 4]) -> i32 {
        table[self as usize]
    }

    pub fn from_u8(val: u8) -> Option<Self> {
        match val {
            0 => Some(Self::Lane0Control),
            1 => Some(Self::Lane1Buffer),
            2 => Some(Self::Lane2Bulk),
            3 => Some(Self::Lane3Video),
            _ => None,
        }
    }
}

/// Parsed 4-byte `waypipe` packet header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WmsgHeader {
    pub raw: u32,
    pub unpadded_len: usize,
    pub wire_len: usize,
    pub msg_type: WmsgType,
}

impl WmsgHeader {
    pub fn parse(raw: u32) -> io::Result<Self> {
        let unpadded_len = (raw >> 5) as usize;
        if unpadded_len < 4 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid WMSG unpadded length {unpadded_len} (< 4)"),
            ));
        }
        let wire_len = (unpadded_len + 3) & !3;
        if wire_len > MAX_WMSG_WIRE_LEN {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("WMSG wire length {wire_len} exceeds max limit {MAX_WMSG_WIRE_LEN}"),
            ));
        }
        let msg_type = WmsgType::from_tag((raw & 0x1f) as u8);
        Ok(Self {
            raw,
            unpadded_len,
            wire_len,
            msg_type,
        })
    }

    /// Encode a header from `unpadded_len` and `msg_type` (useful for tests/synthetic packets).
    pub fn encode(unpadded_len: usize, msg_type: WmsgType) -> u32 {
        ((unpadded_len as u32) << 5) | ((msg_type.tag() as u32) & 0x1f)
    }

    /// Classify this packet into its Phase 2 lane (Option A: Ordered Core vs Async Pipe).
    /// Large `BufferFill`/`BufferDiff` packets stay on Ordered Core (`Lane0Control`) to prevent
    /// priority inversion and starvation against subsequent commits.
    pub fn classify_lane(&self, _bulk_threshold_bytes: usize) -> StreamLane {
        self.msg_type.lane()
    }
}

/// Read one complete 4-byte-aligned `waypipe` wire packet into a `BytesMut` with `headroom`
/// leading bytes reserved for a transport frame header, avoiding a second allocation + memcpy.
pub async fn read_wmsg_packet_with_headroom<R: AsyncRead + Unpin>(
    reader: &mut R,
    headroom: usize,
) -> io::Result<Option<(WmsgHeader, BytesMut)>> {
    let mut hdr_bytes = [0u8; 4];
    if !read_exact_or_eof(reader, &mut hdr_bytes).await? {
        return Ok(None);
    }
    let hdr = WmsgHeader::parse(u32::from_le_bytes(hdr_bytes))?;
    let total = headroom + hdr.wire_len;
    let mut packet = BytesMut::with_capacity(total);
    packet.resize(headroom, 0);
    packet.put_slice(&hdr_bytes);
    if hdr.wire_len > 4 {
        let payload_start = packet.len();
        packet.resize(total, 0);
        tokio::io::AsyncReadExt::read_exact(reader, &mut packet[payload_start..]).await?;
    }
    Ok(Some((hdr, packet)))
}

/// Read one complete 4-byte-aligned `waypipe` wire packet, or `Ok(None)` on clean EOF.
pub async fn read_wmsg_packet<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> io::Result<Option<(WmsgHeader, Bytes)>> {
    let Some((hdr, buf)) = read_wmsg_packet_with_headroom(reader, 0).await? else {
        return Ok(None);
    };
    Ok(Some((hdr, buf.freeze())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_wmsg_type_video_and_buffer_classification() {
        let video_tags = [13u8, 14, 15, 19, 20];
        let buffer_tags = [5u8, 6];

        for tag in 0..=31u8 {
            let msg = WmsgType::from_tag(tag);
            assert_eq!(
                msg.is_video_msg(),
                video_tags.contains(&tag),
                "unexpected is_video_msg() for {msg:?} (tag {tag})"
            );
            assert_eq!(
                msg.is_buffer_data_msg(),
                buffer_tags.contains(&tag),
                "unexpected is_buffer_data_msg() for {msg:?} (tag {tag})"
            );
        }

        assert!(WmsgType::OpenDMAVidSrc.is_video_msg());
        assert!(WmsgType::OpenDMAVidDst.is_video_msg());
        assert!(WmsgType::SendDMAVidPacket.is_video_msg());
        assert!(WmsgType::OpenDMAVidSrcV2.is_video_msg());
        assert!(WmsgType::OpenDMAVidDstV2.is_video_msg());

        assert!(WmsgType::BufferFill.is_buffer_data_msg());
        assert!(WmsgType::BufferDiff.is_buffer_data_msg());

        assert!(!WmsgType::Protocol.is_video_msg());
        assert!(!WmsgType::Protocol.is_buffer_data_msg());
        assert!(!WmsgType::PipeTransfer.is_video_msg());
        assert!(!WmsgType::PipeTransfer.is_buffer_data_msg());
        assert!(!WmsgType::OpenDMABUF.is_video_msg());
        assert!(!WmsgType::OpenDMABUF.is_buffer_data_msg());
        assert!(!WmsgType::Close.is_video_msg());
        assert!(!WmsgType::Close.is_buffer_data_msg());
        assert!(!WmsgType::Unknown(31).is_video_msg());
        assert!(!WmsgType::Unknown(31).is_buffer_data_msg());
    }
}
