use std::collections::VecDeque;
use std::io::IoSlice;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use bytes::{Buf, Bytes, BytesMut};
use quinn::{RecvStream, SendStream};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::UnixStream;
use tokio::sync::{mpsc, watch, OwnedSemaphorePermit, Semaphore};
use tracing::{debug, info, warn};

use quic_waypipe_core::constants::{
    DISPLAY_CORE_PRIORITY, INPUT_CORE_PRIORITY, PIPE_BULK_PRIORITY,
};

use crate::wire::{
    StreamLane, WmsgHeader, WmsgType, DEFAULT_BULK_THRESHOLD_BYTES, DEFAULT_LANE_PRIORITIES,
    MAX_WMSG_WIRE_LEN, SERVER_INIT_HEADER_LEN,
};

/// Channel mode prefix byte for Phase 2 multi-stream channels.
pub const MODE_MULTI_STREAM: u8 = 0x02;

/// Minimum outbound raw buffer traffic (8 MiB) before warning that `waypipe --video` emitted 0 video packets.
pub const VIDEO_INACTIVE_WARN_BUFFER_BYTES: u64 = 8 * 1024 * 1024;

/// Optional behavior flags and event hooks for a Phase 2 multi-stream bridge channel.
#[derive(Debug, Default, Clone)]
pub struct BridgeV2Options {
    pub video_expected: bool,
    pub video_inactive_tx: Option<mpsc::Sender<u64>>,
}

const V2_FRAME_HDR_LEN: usize = 28;
const STREAM_CHUNK_BYTES: usize = 64 * 1024;
const UDS_SLAB_CAPACITY: usize = 128 * 1024;
const HDR_SLAB_CAPACITY: usize = 8 * 1024;

const CORE_OUTBOUND_MAX_PKTS: usize = 64;
const CORE_OUTBOUND_MAX_BYTES: usize = 192 * 1024;
const PIPE_OUTBOUND_MAX_PKTS: usize = 64;
const PIPE_OUTBOUND_MAX_BYTES: usize = 1024 * 1024;

const PIPE_INBOUND_MAX_PKTS: usize = 32;
const PIPE_INBOUND_MAX_BYTES: usize = 2 * 1024 * 1024;

const OUTBOUND_BATCH_MAX_CHUNKS: usize = 30;
const INBOUND_CORE_BATCH_MAX_CHUNKS: usize = 16;
const CLIENT_PIPE_BACKPRESSURE_PRIORITY: i32 = 75;

const SLOW_IO_WARN_MS: u128 = 200;
const DIAG_INTERVAL: Duration = Duration::from_secs(2);

/// Paired QUIC bidirectional stream.
pub type QuicBiStream = (SendStream, RecvStream);

/// Per-lane packet/byte and dependency barrier telemetry for a Phase 2 bridged UDS channel.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct LaneCounters {
    pub pkts: u64,
    pub bytes: u64,
}

/// Summary statistics returned by `bridge_uds_and_quic_v2`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct BridgeV2Stats {
    pub outbound: [LaneCounters; 4],
    pub inbound: [LaneCounters; 4],
    pub barrier_waits: u64,
    pub outbound_video: LaneCounters,
    pub outbound_buffer: LaneCounters,
    pub warned_video_inactive: bool,
}

#[derive(Default)]
struct AtomicBridgeStats {
    outbound_pkts: [AtomicU64; 4],
    outbound_bytes: [AtomicU64; 4],
    inbound_pkts: [AtomicU64; 4],
    inbound_bytes: [AtomicU64; 4],
    outbound_video_pkts: AtomicU64,
    outbound_video_bytes: AtomicU64,
    outbound_buf_pkts: AtomicU64,
    outbound_buf_bytes: AtomicU64,
    warned_video_inactive: AtomicBool,
    barrier_waits: AtomicU64,
    max_quic_write_ms: AtomicU64,
    core_sem_wait_us: AtomicU64,
    core_sem_wait_count: AtomicU64,
    pipe_sem_wait_us: AtomicU64,
    pipe_sem_wait_count: AtomicU64,
    pipe_boost_count: AtomicU64,
    outbound_queue_max_us: AtomicU64,
    write_chunks_calls: AtomicU64,
    write_chunks_items: AtomicU64,
    uds_writev_calls: AtomicU64,
    uds_writev_slices: AtomicU64,
}

impl AtomicBridgeStats {
    fn record_outbound(&self, lane: StreamLane, bytes: usize) {
        let idx = lane as usize;
        self.outbound_pkts[idx].fetch_add(1, Ordering::Relaxed);
        self.outbound_bytes[idx].fetch_add(bytes as u64, Ordering::Relaxed);
    }

    fn record_outbound_msg(
        &self,
        msg_type: WmsgType,
        bytes: usize,
        check_video_warn: bool,
    ) -> Option<u64> {
        if msg_type.is_video_msg() {
            self.outbound_video_pkts.fetch_add(1, Ordering::Relaxed);
            self.outbound_video_bytes
                .fetch_add(bytes as u64, Ordering::Relaxed);
            return None;
        }
        if msg_type.is_buffer_data_msg() {
            self.outbound_buf_pkts.fetch_add(1, Ordering::Relaxed);
            let total_buf = self
                .outbound_buf_bytes
                .fetch_add(bytes as u64, Ordering::Relaxed)
                + bytes as u64;
            if check_video_warn
                && total_buf >= VIDEO_INACTIVE_WARN_BUFFER_BYTES
                && self.outbound_video_pkts.load(Ordering::Relaxed) == 0
                && !self.warned_video_inactive.swap(true, Ordering::Relaxed)
            {
                return Some(total_buf);
            }
        }
        None
    }

    fn record_inbound(&self, lane_idx: usize, bytes: usize) {
        self.inbound_pkts[lane_idx].fetch_add(1, Ordering::Relaxed);
        self.inbound_bytes[lane_idx].fetch_add(bytes as u64, Ordering::Relaxed);
    }

    fn record_quic_write_ms(&self, ms: u64) {
        self.max_quic_write_ms.fetch_max(ms, Ordering::Relaxed);
    }

    fn take_max_quic_write_ms(&self) -> u64 {
        self.max_quic_write_ms.swap(0, Ordering::Relaxed)
    }

    fn record_outbound_sem_wait(&self, is_pipe: bool, wait_us: u64) {
        if is_pipe {
            self.pipe_sem_wait_us.fetch_add(wait_us, Ordering::Relaxed);
            self.pipe_sem_wait_count.fetch_add(1, Ordering::Relaxed);
        } else {
            self.core_sem_wait_us.fetch_add(wait_us, Ordering::Relaxed);
            self.core_sem_wait_count.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn record_outbound_queue_us(&self, us: u64) {
        self.outbound_queue_max_us.fetch_max(us, Ordering::Relaxed);
    }

    fn take_outbound_queue_max_us(&self) -> u64 {
        self.outbound_queue_max_us.swap(0, Ordering::Relaxed)
    }

    fn record_write_chunks(&self, items: u64) {
        self.write_chunks_calls.fetch_add(1, Ordering::Relaxed);
        self.write_chunks_items.fetch_add(items, Ordering::Relaxed);
    }

    fn record_uds_writev(&self, slices: u64) {
        self.uds_writev_calls.fetch_add(1, Ordering::Relaxed);
        self.uds_writev_slices.fetch_add(slices, Ordering::Relaxed);
    }

    fn snapshot(&self) -> BridgeV2Stats {
        let mut out = BridgeV2Stats::default();
        for i in 0..4 {
            out.outbound[i] = LaneCounters {
                pkts: self.outbound_pkts[i].load(Ordering::Relaxed),
                bytes: self.outbound_bytes[i].load(Ordering::Relaxed),
            };
            out.inbound[i] = LaneCounters {
                pkts: self.inbound_pkts[i].load(Ordering::Relaxed),
                bytes: self.inbound_bytes[i].load(Ordering::Relaxed),
            };
        }
        out.barrier_waits = self.barrier_waits.load(Ordering::Relaxed);
        out.outbound_video = LaneCounters {
            pkts: self.outbound_video_pkts.load(Ordering::Relaxed),
            bytes: self.outbound_video_bytes.load(Ordering::Relaxed),
        };
        out.outbound_buffer = LaneCounters {
            pkts: self.outbound_buf_pkts.load(Ordering::Relaxed),
            bytes: self.outbound_buf_bytes.load(Ordering::Relaxed),
        };
        out.warned_video_inactive = self.warned_video_inactive.load(Ordering::Relaxed);
        out
    }
}

/// Write the 10-byte Phase 2 lane registration header:
/// `[0x02][lane_id: u8][channel_id: u64 LE]`.
pub async fn write_v2_lane_header(
    send: &mut SendStream,
    lane: StreamLane,
    channel_id: u64,
) -> Result<()> {
    let mut buf = [0u8; 10];
    buf[0] = MODE_MULTI_STREAM;
    buf[1] = lane as u8;
    buf[2..10].copy_from_slice(&channel_id.to_le_bytes());
    send.write_all(&buf)
        .await
        .context("failed to write Phase 2 lane registration header")?;
    Ok(())
}

fn effective_core_priority(is_server_side: bool, table: &[i32; 4]) -> i32 {
    if !is_server_side {
        // Client -> Server carries input events, cursor feedback, and buffer release acks.
        table[0].max(INPUT_CORE_PRIORITY)
    } else {
        // Server -> Client carries display buffers/commits; stay below Control (120), Input (100), Audio (90/95).
        DISPLAY_CORE_PRIORITY
    }
}

fn effective_pipe_priority(table: &[i32; 4]) -> i32 {
    if table[2] <= 0 {
        PIPE_BULK_PRIORITY
    } else {
        table[2].clamp(5, 30)
    }
}

async fn wait_prio_change(rx: &mut Option<watch::Receiver<[i32; 4]>>) {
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum PipeBoostLevel {
    None = 0,
    /// Backpressure relief boost capped strictly below Core/Audio priorities.
    Backpressure = 1,
    /// Close/Restart barrier relief boost allowed to match Core priority.
    Barrier = 2,
}

fn effective_boosted_pipe_priority(
    level: PipeBoostLevel,
    is_server_side: bool,
    table: &[i32; 4],
) -> i32 {
    match level {
        PipeBoostLevel::None => effective_pipe_priority(table),
        PipeBoostLevel::Backpressure => {
            if is_server_side {
                DISPLAY_CORE_PRIORITY - 10
            } else {
                CLIENT_PIPE_BACKPRESSURE_PRIORITY
            }
        }
        PipeBoostLevel::Barrier => effective_core_priority(is_server_side, table),
    }
}

fn raise_pipe_boost(
    tx: &watch::Sender<(u64, PipeBoostLevel)>,
    target: PipeBoostLevel,
    stats: &AtomicBridgeStats,
) {
    tx.send_if_modified(|(gen, cur)| {
        if *cur < target {
            *gen = gen.wrapping_add(1);
            *cur = target;
            stats.pipe_boost_count.fetch_add(1, Ordering::Relaxed);
            true
        } else {
            false
        }
    });
}

async fn wait_boost_change(rx: &mut Option<watch::Receiver<(u64, PipeBoostLevel)>>) {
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

enum OutboundChunks {
    One(Bytes),
    Two([Bytes; 2]),
}

struct OutboundItem {
    chunks: OutboundChunks,
    byte_len: usize,
    enqueued_at: Instant,
    _permit: OwnedSemaphorePermit,
}

struct LaneWriterState {
    channel_id: u64,
    side: &'static str,
    lane: StreamLane,
    is_server_side: bool,
    send: SendStream,
    prio_rx: Option<watch::Receiver<[i32; 4]>>,
    boost_rx: Option<watch::Receiver<(u64, PipeBoostLevel)>>,
    boost_tx: Option<watch::Sender<(u64, PipeBoostLevel)>>,
    pipe_sem: Option<Arc<Semaphore>>,
    current_prios: [i32; 4],
    boost_level: PipeBoostLevel,
    stats: Arc<AtomicBridgeStats>,
}

impl LaneWriterState {
    fn apply_current_priority(&self) {
        let next = match self.lane {
            StreamLane::Lane0Control => {
                effective_core_priority(self.is_server_side, &self.current_prios)
            }
            StreamLane::Lane2Bulk => effective_boosted_pipe_priority(
                self.boost_level,
                self.is_server_side,
                &self.current_prios,
            ),
            _ => self.current_prios[self.lane as usize],
        };
        let _ = self.send.set_priority(next);
    }

    fn update_priority_from_watch(&mut self) {
        if let Some(ref mut r) = self.prio_rx {
            self.current_prios = *r.borrow_and_update();
            self.apply_current_priority();
        }
    }

    fn apply_boost_from_watch(&mut self) {
        if let Some(ref mut r) = self.boost_rx {
            let (_, level) = *r.borrow_and_update();
            if level != self.boost_level {
                self.boost_level = level;
                self.apply_current_priority();
            }
        }
    }

    async fn write_batch_reactive(
        &mut self,
        chunks: &mut [Bytes],
        total_bytes: usize,
    ) -> Result<()> {
        let start = Instant::now();
        let mut idx = 0usize;
        while idx < chunks.len() {
            if chunks[idx].is_empty() {
                idx += 1;
                continue;
            }
            tokio::select! {
                biased;
                res = self.send.write_chunks(&mut chunks[idx..]) => {
                    let written = res.context("failed to write chunks onto QUIC lane")?;
                    self.stats
                        .record_write_chunks(u64::try_from(chunks[idx..].len()).unwrap_or(u64::MAX));
                    if written.bytes == 0 && written.chunks == 0 {
                        bail!("QUIC lane {:?} write_chunks made no progress", self.lane);
                    }
                    idx += written.chunks;
                }
                _ = wait_prio_change(&mut self.prio_rx) => self.update_priority_from_watch(),
                _ = wait_boost_change(&mut self.boost_rx) => self.apply_boost_from_watch(),
            }
        }
        let elapsed_ms = start.elapsed().as_millis();
        self.stats
            .record_quic_write_ms(u64::try_from(elapsed_ms).unwrap_or(u64::MAX));
        if elapsed_ms >= SLOW_IO_WARN_MS {
            warn!(
                channel_id = self.channel_id,
                side = self.side,
                lane = ?self.lane,
                write_ms = elapsed_ms as u64,
                bytes = total_bytes,
                "slow QUIC lane write"
            );
        }
        Ok(())
    }
}

fn push_outbound_item_to_batch(
    item: OutboundItem,
    batch_chunks: &mut Vec<Bytes>,
    batch_permits: &mut Vec<OwnedSemaphorePermit>,
    batch_bytes: &mut usize,
    stats: &AtomicBridgeStats,
) {
    let queue_us = u64::try_from(item.enqueued_at.elapsed().as_micros()).unwrap_or(u64::MAX);
    stats.record_outbound_queue_us(queue_us);
    *batch_bytes += item.byte_len;
    batch_permits.push(item._permit);
    match item.chunks {
        OutboundChunks::One(b) => batch_chunks.push(b),
        OutboundChunks::Two([a, b]) => {
            batch_chunks.push(a);
            batch_chunks.push(b);
        }
    }
}

async fn run_lane_writer(
    mut state: LaneWriterState,
    mut rx: mpsc::Receiver<OutboundItem>,
) -> Result<()> {
    let mut batch_chunks: Vec<Bytes> = Vec::with_capacity(OUTBOUND_BATCH_MAX_CHUNKS + 2);
    let mut batch_permits: Vec<OwnedSemaphorePermit> = Vec::with_capacity(OUTBOUND_BATCH_MAX_CHUNKS);
    loop {
        tokio::select! {
            biased;
            chunk = rx.recv() => {
                match chunk {
                    Some(first) => {
                        batch_chunks.clear();
                        batch_permits.clear();
                        let mut batch_bytes = 0usize;
                        push_outbound_item_to_batch(
                            first,
                            &mut batch_chunks,
                            &mut batch_permits,
                            &mut batch_bytes,
                            &state.stats,
                        );
                        while batch_chunks.len() < OUTBOUND_BATCH_MAX_CHUNKS && batch_bytes < STREAM_CHUNK_BYTES {
                            match rx.try_recv() {
                                Ok(next) => {
                                    push_outbound_item_to_batch(
                                        next,
                                        &mut batch_chunks,
                                        &mut batch_permits,
                                        &mut batch_bytes,
                                        &state.stats,
                                    );
                                }
                                Err(_) => break,
                            }
                        }
                        state
                            .write_batch_reactive(&mut batch_chunks, batch_bytes)
                            .await?;
                        batch_chunks.clear();
                        batch_permits.clear();

                        if state.lane == StreamLane::Lane2Bulk {
                            if let Some(ref mut brx) = state.boost_rx {
                                if brx.has_changed().unwrap_or(false) {
                                    state.apply_boost_from_watch();
                                }
                            }
                            let should_clear = match state.boost_level {
                                PipeBoostLevel::None => false,
                                PipeBoostLevel::Backpressure => {
                                    rx.is_empty()
                                        || state.pipe_sem.as_ref().is_some_and(|s| {
                                            s.available_permits() >= PIPE_OUTBOUND_MAX_BYTES / 2
                                        })
                                }
                                PipeBoostLevel::Barrier => rx.is_empty(),
                            };
                            if should_clear {
                                let cleared_from = state.boost_level;
                                if let Some(ref btx) = state.boost_tx {
                                    btx.send_if_modified(|(gen, cur)| {
                                        if *cur <= cleared_from && *cur != PipeBoostLevel::None {
                                            *gen = gen.wrapping_add(1);
                                            *cur = PipeBoostLevel::None;
                                            true
                                        } else {
                                            false
                                        }
                                    });
                                }
                                if let Some(ref mut brx) = state.boost_rx {
                                    let (_, next_lvl) = *brx.borrow_and_update();
                                    if next_lvl != state.boost_level {
                                        state.boost_level = next_lvl;
                                        state.apply_current_priority();
                                    }
                                } else {
                                    state.boost_level = PipeBoostLevel::None;
                                    state.apply_current_priority();
                                }
                            }
                        }
                    }
                    None => break,
                }
            }
            _ = wait_prio_change(&mut state.prio_rx) => state.update_priority_from_watch(),
            _ = wait_boost_change(&mut state.boost_rx) => state.apply_boost_from_watch(),
        }
    }
    let _ = state.send.finish();
    Ok(())
}

fn write_v2_frame_header(
    dst: &mut [u8; V2_FRAME_HDR_LEN],
    order_seq: u64,
    pipe_seq: u64,
    dep_seq: u64,
    wire_len: u32,
) {
    dst[0..8].copy_from_slice(&order_seq.to_le_bytes());
    dst[8..16].copy_from_slice(&pipe_seq.to_le_bytes());
    dst[16..24].copy_from_slice(&dep_seq.to_le_bytes());
    dst[24..28].copy_from_slice(&wire_len.to_le_bytes());
}

fn alloc_v2_header(
    hdr_slab: &mut BytesMut,
    order_seq: u64,
    pipe_seq: u64,
    dep_seq: u64,
    wire_len: u32,
) -> Bytes {
    if hdr_slab.capacity() - hdr_slab.len() < V2_FRAME_HDR_LEN {
        *hdr_slab = BytesMut::with_capacity(HDR_SLAB_CAPACITY);
    }
    let mut h = [0u8; V2_FRAME_HDR_LEN];
    write_v2_frame_header(&mut h, order_seq, pipe_seq, dep_seq, wire_len);
    hdr_slab.extend_from_slice(&h);
    hdr_slab.split_to(V2_FRAME_HDR_LEN).freeze()
}

fn take_slab_chunk(slab: &mut BytesMut, take: usize, isolate_pipe_slab: bool) -> Bytes {
    if isolate_pipe_slab && (slab.len() > take || take <= 16 * 1024) {
        let b = Bytes::copy_from_slice(&slab[..take]);
        slab.advance(take);
        b
    } else {
        slab.split_to(take).freeze()
    }
}

async fn enqueue_outbound_item(
    tx: &mpsc::Sender<OutboundItem>,
    sem: &Arc<Semaphore>,
    budget_bytes: usize,
    chunks: OutboundChunks,
    byte_len: usize,
    boost_tx: Option<&watch::Sender<(u64, PipeBoostLevel)>>,
    stats: &AtomicBridgeStats,
) -> Result<()> {
    let is_pipe = boost_tx.is_some();
    let cost = u32::try_from(byte_len.clamp(1, budget_bytes)).unwrap_or(u32::MAX);
    let permit = match sem.clone().try_acquire_many_owned(cost) {
        Ok(p) => p,
        Err(_) => {
            if let Some(b) = boost_tx {
                raise_pipe_boost(b, PipeBoostLevel::Backpressure, stats);
            }
            let wait_start = Instant::now();
            let p = sem
                .clone()
                .acquire_many_owned(cost)
                .await
                .map_err(|_| anyhow::anyhow!("outbound semaphore closed"))?;
            let wait_us = u64::try_from(wait_start.elapsed().as_micros()).unwrap_or(u64::MAX);
            stats.record_outbound_sem_wait(is_pipe, wait_us);
            p
        }
    };
    let item = OutboundItem {
        chunks,
        byte_len,
        enqueued_at: Instant::now(),
        _permit: permit,
    };
    match tx.try_send(item) {
        Ok(()) => Ok(()),
        Err(mpsc::error::TrySendError::Full(item)) => {
            if let Some(b) = boost_tx {
                raise_pipe_boost(b, PipeBoostLevel::Backpressure, stats);
            }
            let wait_start = Instant::now();
            tx.send(item)
                .await
                .map_err(|_| anyhow::anyhow!("lane writer closed"))?;
            let wait_us = u64::try_from(wait_start.elapsed().as_micros()).unwrap_or(u64::MAX);
            stats.record_outbound_sem_wait(is_pipe, wait_us);
            Ok(())
        }
        Err(mpsc::error::TrySendError::Closed(_)) => {
            bail!("lane writer closed");
        }
    }
}

async fn ensure_slab_bytes(
    uds_read: &mut OwnedReadHalf,
    slab: &mut BytesMut,
    min_bytes: usize,
) -> Result<bool> {
    if slab.len() >= min_bytes {
        return Ok(true);
    }
    let need = min_bytes - slab.len();
    if slab.capacity() - slab.len() < STREAM_CHUNK_BYTES.max(need) {
        slab.reserve(UDS_SLAB_CAPACITY.max(need));
    }
    while slab.len() < min_bytes {
        let n = uds_read
            .read_buf(slab)
            .await
            .context("failed reading from UDS")?;
        if n == 0 {
            if slab.is_empty() {
                return Ok(false);
            }
            bail!("unexpected EOF on UDS ({} trailing bytes)", slab.len());
        }
    }
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
async fn outbound_pump(
    mut uds_read: OwnedReadHalf,
    core_send: SendStream,
    pipe_send: SendStream,
    is_server_side: bool,
    channel_id: u64,
    lane_priorities: Option<watch::Receiver<[i32; 4]>>,
    options: BridgeV2Options,
    stats: Arc<AtomicBridgeStats>,
) -> Result<()> {
    let side = if is_server_side { "server" } else { "client" };
    let initial_prios = lane_priorities
        .as_ref()
        .map(|r| *r.borrow())
        .unwrap_or(DEFAULT_LANE_PRIORITIES);
    let _ = core_send.set_priority(effective_core_priority(is_server_side, &initial_prios));
    let _ = pipe_send.set_priority(effective_pipe_priority(&initial_prios));

    let (tx_core, rx_core) = mpsc::channel::<OutboundItem>(CORE_OUTBOUND_MAX_PKTS);
    let (tx_pipe, rx_pipe) = mpsc::channel::<OutboundItem>(PIPE_OUTBOUND_MAX_PKTS);
    let core_sem = Arc::new(Semaphore::new(CORE_OUTBOUND_MAX_BYTES));
    let pipe_sem = Arc::new(Semaphore::new(PIPE_OUTBOUND_MAX_BYTES));
    let (pipe_boost_tx, pipe_boost_rx) = watch::channel((0u64, PipeBoostLevel::None));
    let pipe_boost_tx_writer = pipe_boost_tx.clone();
    let pipe_sem_writer = Arc::clone(&pipe_sem);

    let writers = {
        let stats_core = Arc::clone(&stats);
        let stats_pipe = Arc::clone(&stats);
        async move {
            let core_state = LaneWriterState {
                channel_id,
                side,
                lane: StreamLane::Lane0Control,
                is_server_side,
                send: core_send,
                prio_rx: lane_priorities.clone(),
                boost_rx: None,
                boost_tx: None,
                pipe_sem: None,
                current_prios: initial_prios,
                boost_level: PipeBoostLevel::None,
                stats: stats_core,
            };
            let pipe_state = LaneWriterState {
                channel_id,
                side,
                lane: StreamLane::Lane2Bulk,
                is_server_side,
                send: pipe_send,
                prio_rx: lane_priorities,
                boost_rx: Some(pipe_boost_rx),
                boost_tx: Some(pipe_boost_tx_writer),
                pipe_sem: Some(pipe_sem_writer),
                current_prios: initial_prios,
                boost_level: PipeBoostLevel::None,
                stats: stats_pipe,
            };
            tokio::try_join!(
                run_lane_writer(core_state, rx_core),
                run_lane_writer(pipe_state, rx_pipe),
            )?;
            Ok::<(), anyhow::Error>(())
        }
    };

    let reader = async move {
        let mut slab = BytesMut::with_capacity(UDS_SLAB_CAPACITY);
        let mut hdr_slab = BytesMut::with_capacity(HDR_SLAB_CAPACITY);
        if is_server_side {
            if !ensure_slab_bytes(&mut uds_read, &mut slab, SERVER_INIT_HEADER_LEN)
                .await
                .context("failed reading initial 16-byte waypipe server header")?
            {
                return Ok::<(), anyhow::Error>(());
            }
            let init_hdr = slab.split_to(SERVER_INIT_HEADER_LEN).freeze();
            enqueue_outbound_item(
                &tx_core,
                &core_sem,
                CORE_OUTBOUND_MAX_BYTES,
                OutboundChunks::One(init_hdr),
                SERVER_INIT_HEADER_LEN,
                None,
                &stats,
            )
            .await?;
        }

        let mut order_seq: u64 = 0;
        let mut pipe_seq: u64 = 0;
        let mut last_pipe_dep_order: u64 = 0;
        let mut after_inject_rids = false;

        while ensure_slab_bytes(&mut uds_read, &mut slab, 4)
            .await
            .context("failed reading WMSG packet header from UDS")?
        {
            let raw_hdr = u32::from_le_bytes(slab[0..4].try_into().unwrap());
            let hdr = WmsgHeader::parse(raw_hdr).context("invalid WMSG packet from UDS")?;
            let wire_len = hdr.wire_len;
            let wire_len_u32 =
                u32::try_from(wire_len).context("WMSG packet length overflows u32")?;
            let lane = hdr.msg_type.lane();
            stats.record_outbound(lane, wire_len);
            if let Some(total_buf_bytes) = stats.record_outbound_msg(
                hdr.msg_type,
                wire_len,
                is_server_side && options.video_expected,
            ) {
                warn!(
                    channel_id,
                    side,
                    buf_mb = format_args!("{:.2}", total_buf_bytes as f64 / (1024.0 * 1024.0)),
                    "waypipe --video is configured, but 0 video packets were sent while heavy BufferFill/BufferDiff traffic is active (app may be using an alpha DMABUF format such as ARGB8888/AR24 that waypipe cannot video-encode, or SHM/--no-gpu fallback is active)"
                );
                if let Some(ref tx) = options.video_inactive_tx {
                    let _ = tx.try_send(total_buf_bytes);
                }
            }

            let (v2_hdr_bytes, is_pipe) = if hdr.msg_type.is_async_pipe_msg() {
                pipe_seq += 1;
                (
                    alloc_v2_header(&mut hdr_slab, 0, pipe_seq, last_pipe_dep_order, wire_len_u32),
                    true,
                )
            } else {
                order_seq += 1;
                let is_inject_proto = hdr.msg_type == WmsgType::Protocol && after_inject_rids;
                if hdr.msg_type.is_pipe_open()
                    || hdr.msg_type == WmsgType::InjectRIDs
                    || is_inject_proto
                {
                    last_pipe_dep_order = order_seq;
                }
                let dep_pipe = if hdr.msg_type.needs_pipe_barrier() {
                    if pipe_seq > 0 {
                        raise_pipe_boost(&pipe_boost_tx, PipeBoostLevel::Barrier, &stats);
                    }
                    pipe_seq
                } else {
                    0
                };
                after_inject_rids = hdr.msg_type == WmsgType::InjectRIDs;
                (
                    alloc_v2_header(&mut hdr_slab, order_seq, 0, dep_pipe, wire_len_u32),
                    false,
                )
            };

            let (tx, sem, budget, boost) = if is_pipe {
                (&tx_pipe, &pipe_sem, PIPE_OUTBOUND_MAX_BYTES, Some(&pipe_boost_tx))
            } else {
                (&tx_core, &core_sem, CORE_OUTBOUND_MAX_BYTES, None)
            };

            let mut remaining = wire_len;
            let first_take = remaining.min(slab.len()).min(STREAM_CHUNK_BYTES);
            let first_chunk = take_slab_chunk(&mut slab, first_take, is_pipe);
            remaining -= first_take;
            enqueue_outbound_item(
                tx,
                sem,
                budget,
                OutboundChunks::Two([v2_hdr_bytes, first_chunk]),
                V2_FRAME_HDR_LEN + first_take,
                boost,
                &stats,
            )
            .await?;

            while remaining > 0 {
                if slab.is_empty() {
                    if slab.capacity() < STREAM_CHUNK_BYTES {
                        slab.reserve(UDS_SLAB_CAPACITY);
                    }
                    let n = uds_read
                        .read_buf(&mut slab)
                        .await
                        .context("failed reading WMSG payload chunk from UDS")?;
                    if n == 0 {
                        bail!("unexpected EOF mid-WMSG packet ({remaining} bytes remaining)");
                    }
                }
                let take = remaining.min(slab.len()).min(STREAM_CHUNK_BYTES);
                let chunk = take_slab_chunk(&mut slab, take, is_pipe);
                remaining -= take;
                enqueue_outbound_item(
                    tx,
                    sem,
                    budget,
                    OutboundChunks::One(chunk),
                    take,
                    boost,
                    &stats,
                )
                .await?;
            }
        }
        Ok(())
    };

    tokio::try_join!(reader, writers)?;
    Ok(())
}

struct InboundPipeChunk {
    pipe_seq: u64,
    dep_seq: u64,
    wire_len: usize,
    is_first: bool,
    is_last: bool,
    chunk: Bytes,
    _permit: OwnedSemaphorePermit,
}

struct PendingCoreHdr {
    order_seq: u64,
    dep_seq: u64,
    wire_len: usize,
}

fn packet_msg_type(payload: &[u8]) -> Option<WmsgType> {
    if payload.len() < 4 {
        return None;
    }
    let raw = u32::from_le_bytes(payload[0..4].try_into().unwrap());
    Some(WmsgType::from_tag((raw & 0x1f) as u8))
}

struct FrameHeaderReader {
    buf: [u8; V2_FRAME_HDR_LEN],
    filled: usize,
}

impl FrameHeaderReader {
    fn new() -> Self {
        Self {
            buf: [0u8; V2_FRAME_HDR_LEN],
            filled: 0,
        }
    }

    /// Cancel-safe reader for a 28-byte v2 frame header using Quinn zero-copy `read_chunk`.
    async fn read_next(
        &mut self,
        recv: &mut RecvStream,
        lane: StreamLane,
    ) -> Result<Option<[u8; V2_FRAME_HDR_LEN]>> {
        while self.filled < V2_FRAME_HDR_LEN {
            let need = V2_FRAME_HDR_LEN - self.filled;
            match recv
                .read_chunk(need, true)
                .await
                .with_context(|| format!("failed reading {lane:?} frame header"))?
            {
                Some(chunk) => {
                    let len = chunk.bytes.len();
                    if len == 0 {
                        continue;
                    }
                    self.buf[self.filled..self.filled + len].copy_from_slice(&chunk.bytes);
                    self.filled += len;
                }
                None => {
                    if self.filled == 0 {
                        return Ok(None);
                    }
                    bail!(
                        "unexpected EOF inside {lane:?} frame header ({} trailing bytes)",
                        self.filled
                    );
                }
            }
        }
        self.filled = 0;
        Ok(Some(self.buf))
    }
}

/// Cancel-safe, coalescing zero-copy reader for Ordered Core (`Lane0Control`) so multiple
/// small Wayland messages arriving in a single QUIC read can be parsed and batched without
/// per-packet `RecvStream::read_chunk` locks.
struct CoreChunkReader {
    pending: VecDeque<Bytes>,
    pending_bytes: usize,
    eof: bool,
}

impl CoreChunkReader {
    fn new() -> Self {
        Self {
            pending: VecDeque::with_capacity(8),
            pending_bytes: 0,
            eof: false,
        }
    }

    fn buffered_bytes(&self) -> usize {
        self.pending_bytes
    }

    fn push_back_unread(&mut self, bytes: Bytes) {
        if !bytes.is_empty() {
            debug_assert!(self.pending.is_empty());
            self.pending_bytes += bytes.len();
            self.pending.push_back(bytes);
        }
    }

    async fn fill_at_least(&mut self, recv: &mut RecvStream, min_bytes: usize) -> Result<bool> {
        while self.pending_bytes < min_bytes && !self.eof {
            match recv.read_chunk(STREAM_CHUNK_BYTES, true).await? {
                Some(chunk) => {
                    if !chunk.bytes.is_empty() {
                        self.pending_bytes += chunk.bytes.len();
                        self.pending.push_back(chunk.bytes);
                    }
                }
                None => {
                    self.eof = true;
                    break;
                }
            }
        }
        Ok(self.pending_bytes >= min_bytes)
    }

    fn take_exact_into(&mut self, dst: &mut [u8]) {
        let mut off = 0usize;
        while off < dst.len() {
            let front = self.pending.front_mut().expect("CoreChunkReader underflow");
            let take = (dst.len() - off).min(front.len());
            dst[off..off + take].copy_from_slice(&front[..take]);
            off += take;
            self.pending_bytes -= take;
            if take == front.len() {
                self.pending.pop_front();
            } else {
                front.advance(take);
            }
        }
    }

    fn take_up_to(
        &mut self,
        max_bytes: usize,
        out: &mut Vec<Bytes>,
        first4: &mut [u8; 4],
        first4_len: &mut usize,
    ) -> usize {
        let mut taken = 0usize;
        while taken < max_bytes {
            let Some(front) = self.pending.front_mut() else {
                break;
            };
            let need = max_bytes - taken;
            let chunk = if front.len() <= need {
                self.pending.pop_front().unwrap()
            } else {
                front.split_to(need)
            };
            self.pending_bytes -= chunk.len();
            if *first4_len < 4 {
                let copy = (4 - *first4_len).min(chunk.len());
                first4[*first4_len..*first4_len + copy].copy_from_slice(&chunk[..copy]);
                *first4_len += copy;
            }
            taken += chunk.len();
            out.push(chunk);
        }
        taken
    }

    async fn read_init_header(
        &mut self,
        recv: &mut RecvStream,
    ) -> Result<Option<[u8; SERVER_INIT_HEADER_LEN]>> {
        if !self
            .fill_at_least(recv, SERVER_INIT_HEADER_LEN)
            .await
            .context("failed reading initial 16-byte waypipe header from Ordered Core")?
        {
            if self.pending_bytes == 0 {
                return Ok(None);
            }
            bail!(
                "unexpected EOF inside initial 16-byte waypipe header ({} trailing bytes)",
                self.pending_bytes
            );
        }
        let mut hdr = [0u8; SERVER_INIT_HEADER_LEN];
        self.take_exact_into(&mut hdr);
        Ok(Some(hdr))
    }

    async fn read_next_header(
        &mut self,
        recv: &mut RecvStream,
    ) -> Result<Option<[u8; V2_FRAME_HDR_LEN]>> {
        if !self
            .fill_at_least(recv, V2_FRAME_HDR_LEN)
            .await
            .context("failed reading Lane0Control frame header")?
        {
            if self.pending_bytes == 0 {
                return Ok(None);
            }
            bail!(
                "unexpected EOF inside Lane0Control frame header ({} trailing bytes)",
                self.pending_bytes
            );
        }
        let mut hdr = [0u8; V2_FRAME_HDR_LEN];
        self.take_exact_into(&mut hdr);
        Ok(Some(hdr))
    }

    fn pop_buffered_header(&mut self) -> Option<[u8; V2_FRAME_HDR_LEN]> {
        if self.pending_bytes < V2_FRAME_HDR_LEN {
            return None;
        }
        let mut hdr = [0u8; V2_FRAME_HDR_LEN];
        self.take_exact_into(&mut hdr);
        Some(hdr)
    }
}

fn parse_core_header(hdr: &[u8; V2_FRAME_HDR_LEN], expected_core_seq: &mut u64) -> Result<PendingCoreHdr> {
    let order_seq = u64::from_le_bytes(hdr[0..8].try_into().unwrap());
    let pipe_seq = u64::from_le_bytes(hdr[8..16].try_into().unwrap());
    let dep_seq = u64::from_le_bytes(hdr[16..24].try_into().unwrap());
    let wire_len = u32::from_le_bytes(hdr[24..28].try_into().unwrap()) as usize;

    if order_seq != *expected_core_seq || pipe_seq != 0 {
        bail!(
            "invalid Ordered Core frame tuple (order_seq={order_seq}, expected={}, pipe_seq={pipe_seq})",
            *expected_core_seq
        );
    }
    *expected_core_seq += 1;
    if !(4..=MAX_WMSG_WIRE_LEN).contains(&wire_len) {
        bail!("invalid Phase 2 frame wire_len {wire_len}");
    }
    Ok(PendingCoreHdr {
        order_seq,
        dep_seq,
        wire_len,
    })
}

async fn read_pipe_frames(
    mut recv: RecvStream,
    tx: mpsc::Sender<InboundPipeChunk>,
    sem: Arc<Semaphore>,
) -> Result<()> {
    let mut expected_pipe_seq: u64 = 1;
    let mut hdr_reader = FrameHeaderReader::new();
    while let Some(hdr) = hdr_reader.read_next(&mut recv, StreamLane::Lane2Bulk).await? {
        let order_seq = u64::from_le_bytes(hdr[0..8].try_into().unwrap());
        let pipe_seq = u64::from_le_bytes(hdr[8..16].try_into().unwrap());
        let dep_seq = u64::from_le_bytes(hdr[16..24].try_into().unwrap());
        let wire_len = u32::from_le_bytes(hdr[24..28].try_into().unwrap()) as usize;

        if pipe_seq != expected_pipe_seq || order_seq != 0 {
            bail!(
                "invalid Async Pipe frame tuple (pipe_seq={pipe_seq}, expected={expected_pipe_seq}, order_seq={order_seq})"
            );
        }
        expected_pipe_seq += 1;

        if !(4..=MAX_WMSG_WIRE_LEN).contains(&wire_len) {
            bail!("invalid Phase 2 frame wire_len {wire_len}");
        }

        let mut remaining = wire_len;
        let mut is_first = true;
        while remaining > 0 {
            let want = remaining.min(STREAM_CHUNK_BYTES);
            let cost = u32::try_from(want).unwrap_or(u32::MAX);
            let Ok(mut permit) = sem.clone().acquire_many_owned(cost).await else {
                return Ok(());
            };
            let bytes = loop {
                let chunk = recv
                    .read_chunk(want, true)
                    .await
                    .context("failed reading Phase 2 pipe frame chunk")?
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "unexpected EOF inside pipe payload ({remaining} bytes remaining)"
                        )
                    })?;
                if !chunk.bytes.is_empty() {
                    break chunk.bytes;
                }
            };
            let actual = bytes.len();
            let chunk_permit = if actual < want {
                permit
                    .split(actual)
                    .expect("read_chunk returned more bytes than requested")
            } else {
                permit
            };
            remaining -= actual;
            let is_last = remaining == 0;
            if tx
                .send(InboundPipeChunk {
                    pipe_seq,
                    dep_seq,
                    wire_len,
                    is_first,
                    is_last,
                    chunk: bytes,
                    _permit: chunk_permit,
                })
                .await
                .is_err()
            {
                return Ok(());
            }
            is_first = false;
        }
    }
    Ok(())
}

async fn write_uds_timed(
    uds_write: &mut OwnedWriteHalf,
    payload: &[u8],
    channel_id: u64,
    side: &'static str,
    lane: StreamLane,
    max_uds_write_ms: &mut u64,
) -> Result<()> {
    let start = Instant::now();
    uds_write
        .write_all(payload)
        .await
        .context("failed to write packet chunk to UDS")?;
    let elapsed_ms = start.elapsed().as_millis();
    let elapsed_u64 = u64::try_from(elapsed_ms).unwrap_or(u64::MAX);
    if elapsed_u64 > *max_uds_write_ms {
        *max_uds_write_ms = elapsed_u64;
    }
    if elapsed_ms >= SLOW_IO_WARN_MS {
        warn!(
            channel_id,
            side,
            ?lane,
            uds_write_ms = elapsed_u64,
            bytes = payload.len(),
            "slow downstream UDS write"
        );
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn write_chunks_vectored_timed(
    uds_write: &mut OwnedWriteHalf,
    chunks: &[Bytes],
    total_bytes: usize,
    channel_id: u64,
    side: &'static str,
    lane: StreamLane,
    max_uds_write_ms: &mut u64,
    stats: &AtomicBridgeStats,
) -> Result<()> {
    let start = Instant::now();
    let mut idx = 0usize;
    let mut off = 0usize;
    while idx < chunks.len() {
        if off >= chunks[idx].len() {
            idx += 1;
            off = 0;
            continue;
        }
        let mut iovs = [IoSlice::new(&[]); 16];
        let mut count = 0usize;
        for c in &chunks[idx..] {
            if count >= iovs.len() {
                break;
            }
            let slice = if count == 0 { &c[off..] } else { c.as_ref() };
            if !slice.is_empty() {
                iovs[count] = IoSlice::new(slice);
                count += 1;
            }
        }
        if count == 0 {
            break;
        }
        let mut n = uds_write
            .write_vectored(&iovs[..count])
            .await
            .context("failed to write vectored packet batch to UDS")?;
        stats.record_uds_writev(count as u64);
        if n == 0 {
            bail!("UDS write_vectored returned 0 bytes");
        }
        while idx < chunks.len() && n > 0 {
            let avail = chunks[idx].len() - off;
            if n >= avail {
                n -= avail;
                idx += 1;
                off = 0;
            } else {
                off += n;
                n = 0;
            }
        }
    }
    let elapsed_ms = start.elapsed().as_millis();
    let elapsed_u64 = u64::try_from(elapsed_ms).unwrap_or(u64::MAX);
    if elapsed_u64 > *max_uds_write_ms {
        *max_uds_write_ms = elapsed_u64;
    }
    if elapsed_ms >= SLOW_IO_WARN_MS {
        warn!(
            channel_id,
            side,
            ?lane,
            uds_write_ms = elapsed_u64,
            bytes = total_bytes,
            "slow downstream vectored UDS write"
        );
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn flush_core_write_batch(
    uds_write: &mut OwnedWriteHalf,
    batch: &mut Vec<Bytes>,
    batch_bytes: &mut usize,
    channel_id: u64,
    side: &'static str,
    max_uds_write_ms: &mut u64,
    stats: &AtomicBridgeStats,
) -> Result<()> {
    if batch.is_empty() {
        return Ok(());
    }
    write_chunks_vectored_timed(
        uds_write,
        batch,
        *batch_bytes,
        channel_id,
        side,
        StreamLane::Lane0Control,
        max_uds_write_ms,
        stats,
    )
    .await?;
    batch.clear();
    *batch_bytes = 0;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn stream_core_payload_to_uds(
    core_reader: &mut CoreChunkReader,
    core_recv: &mut RecvStream,
    uds_write: &mut OwnedWriteHalf,
    wire_len: usize,
    channel_id: u64,
    side: &'static str,
    max_uds_write_ms: &mut u64,
    stats: &AtomicBridgeStats,
) -> Result<Option<WmsgType>> {
    let mut remaining = wire_len;
    let mut first4 = [0u8; 4];
    let mut first4_len = 0usize;

    if core_reader.buffered_bytes() > 0 {
        let mut buffered = Vec::with_capacity(8);
        let taken = core_reader.take_up_to(remaining, &mut buffered, &mut first4, &mut first4_len);
        if taken > 0 {
            write_chunks_vectored_timed(
                uds_write,
                &buffered,
                taken,
                channel_id,
                side,
                StreamLane::Lane0Control,
                max_uds_write_ms,
                stats,
            )
            .await?;
            remaining -= taken;
        }
    }

    while remaining > 0 {
        let chunk = core_recv
            .read_chunk(STREAM_CHUNK_BYTES, true)
            .await
            .context("failed reading Ordered Core payload chunk")?
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "unexpected EOF inside Ordered Core payload ({remaining} bytes remaining)"
                )
            })?;
        let bytes = chunk.bytes;
        if bytes.is_empty() {
            continue;
        }
        let take = remaining.min(bytes.len());
        if first4_len < 4 {
            let copy = (4 - first4_len).min(take);
            first4[first4_len..first4_len + copy].copy_from_slice(&bytes[..copy]);
            first4_len += copy;
        }
        write_uds_timed(
            uds_write,
            &bytes[..take],
            channel_id,
            side,
            StreamLane::Lane0Control,
            max_uds_write_ms,
        )
        .await?;
        remaining -= take;
        if take < bytes.len() {
            core_reader.push_back_unread(bytes.slice(take..));
        }
    }
    Ok((first4_len == 4)
        .then(|| packet_msg_type(&first4))
        .flatten())
}

async fn inbound_pump(
    mut uds_write: OwnedWriteHalf,
    mut core_recv: RecvStream,
    pipe_recv: RecvStream,
    is_server_side: bool,
    channel_id: u64,
    stats: Arc<AtomicBridgeStats>,
) -> Result<()> {
    let side = if is_server_side { "server" } else { "client" };
    let mut core_reader = CoreChunkReader::new();

    if !is_server_side {
        let Some(init_hdr) = core_reader.read_init_header(&mut core_recv).await? else {
            let _ = uds_write.shutdown().await;
            return Ok(());
        };
        uds_write
            .write_all(&init_hdr)
            .await
            .context("failed writing initial 16-byte waypipe header to UDS")?;
    }

    let (pipe_tx, mut pipe_rx) = mpsc::channel::<InboundPipeChunk>(PIPE_INBOUND_MAX_PKTS);
    let pipe_sem = Arc::new(Semaphore::new(PIPE_INBOUND_MAX_BYTES));

    let pipe_reader = read_pipe_frames(pipe_recv, pipe_tx, pipe_sem);

    let reassembler = async move {
        let mut expected_core_seq: u64 = 1;
        let mut completed_order_seq: u64 = 0;
        let mut completed_pipe_seq: u64 = 0;
        let mut in_inject_rids_pair = false;
        let mut pending_core_hdr: Option<PendingCoreHdr> = None;
        let mut in_progress_pipe_seq: Option<u64> = None;
        let mut pipe_buf: VecDeque<InboundPipeChunk> = VecDeque::new();
        let mut pipe_buf_bytes: usize = 0;
        let mut core_closed = false;
        let mut pipe_closed = false;
        let mut dep_pipe_wait_since: Option<Instant> = None;
        let mut max_uds_write_ms: u64 = 0;

        let mut core_write_batch: Vec<Bytes> = Vec::with_capacity(INBOUND_CORE_BATCH_MAX_CHUNKS);
        let mut core_batch_bytes: usize = 0;
        let mut pipe_write_batch: Vec<Bytes> = Vec::with_capacity(16);
        let mut pipe_drain_items: Vec<InboundPipeChunk> = Vec::with_capacity(16);

        let mut last_diag_at = Instant::now();
        let mut prev_snap = stats.snapshot();
        let mut prev_core_wait_us = 0u64;
        let mut prev_core_wait_cnt = 0u64;
        let mut prev_pipe_wait_us = 0u64;
        let mut prev_pipe_wait_cnt = 0u64;
        let mut prev_boost_cnt = 0u64;
        let mut prev_wc_calls = 0u64;
        let mut prev_wc_items = 0u64;
        let mut prev_wv_calls = 0u64;
        let mut prev_wv_slices = 0u64;
        let mut diag_tick = tokio::time::interval(DIAG_INTERVAL);
        diag_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        diag_tick.tick().await;

        loop {
            loop {
                if in_progress_pipe_seq.is_none() {
                    if pending_core_hdr.is_none() && !core_closed {
                        if let Some(hdr) = core_reader.pop_buffered_header() {
                            pending_core_hdr =
                                Some(parse_core_header(&hdr, &mut expected_core_seq)?);
                        }
                    }

                    if let Some(ref hdr) = pending_core_hdr {
                        if completed_pipe_seq >= hdr.dep_seq {
                            if core_reader.buffered_bytes() >= hdr.wire_len {
                                if core_write_batch.len() >= INBOUND_CORE_BATCH_MAX_CHUNKS
                                    || (core_batch_bytes > 0
                                        && core_batch_bytes + hdr.wire_len > STREAM_CHUNK_BYTES)
                                {
                                    flush_core_write_batch(
                                        &mut uds_write,
                                        &mut core_write_batch,
                                        &mut core_batch_bytes,
                                        channel_id,
                                        side,
                                        &mut max_uds_write_ms,
                                        &stats,
                                    )
                                    .await?;
                                }
                                let hdr = pending_core_hdr.take().unwrap();
                                let mut first4 = [0u8; 4];
                                let mut first4_len = 0usize;
                                let taken = core_reader.take_up_to(
                                    hdr.wire_len,
                                    &mut core_write_batch,
                                    &mut first4,
                                    &mut first4_len,
                                );
                                debug_assert_eq!(taken, hdr.wire_len);
                                core_batch_bytes += taken;
                                let msg_type = (first4_len == 4)
                                    .then(|| packet_msg_type(&first4))
                                    .flatten();
                                stats.record_inbound(
                                    StreamLane::Lane0Control as usize,
                                    hdr.wire_len,
                                );
                                completed_order_seq = hdr.order_seq;
                                in_inject_rids_pair = msg_type == Some(WmsgType::InjectRIDs);
                                dep_pipe_wait_since = None;
                                continue;
                            } else {
                                flush_core_write_batch(
                                    &mut uds_write,
                                    &mut core_write_batch,
                                    &mut core_batch_bytes,
                                    channel_id,
                                    side,
                                    &mut max_uds_write_ms,
                                    &stats,
                                )
                                .await?;
                                let hdr = pending_core_hdr.take().unwrap();
                                let msg_type = stream_core_payload_to_uds(
                                    &mut core_reader,
                                    &mut core_recv,
                                    &mut uds_write,
                                    hdr.wire_len,
                                    channel_id,
                                    side,
                                    &mut max_uds_write_ms,
                                    &stats,
                                )
                                .await?;
                                stats.record_inbound(
                                    StreamLane::Lane0Control as usize,
                                    hdr.wire_len,
                                );
                                completed_order_seq = hdr.order_seq;
                                in_inject_rids_pair = msg_type == Some(WmsgType::InjectRIDs);
                                dep_pipe_wait_since = None;
                                continue;
                            }
                        } else {
                            flush_core_write_batch(
                                &mut uds_write,
                                &mut core_write_batch,
                                &mut core_batch_bytes,
                                channel_id,
                                side,
                                &mut max_uds_write_ms,
                                &stats,
                            )
                            .await?;
                            if dep_pipe_wait_since.is_none() {
                                dep_pipe_wait_since = Some(Instant::now());
                                stats.barrier_waits.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    }
                }

                flush_core_write_batch(
                    &mut uds_write,
                    &mut core_write_batch,
                    &mut core_batch_bytes,
                    channel_id,
                    side,
                    &mut max_uds_write_ms,
                    &stats,
                )
                .await?;

                let core_needs_pipe = pending_core_hdr
                    .as_ref()
                    .is_some_and(|hdr| completed_pipe_seq < hdr.dep_seq);
                let can_drain_pipe = if let Some(active_seq) = in_progress_pipe_seq {
                    pipe_buf.front().is_some_and(|f| f.pipe_seq == active_seq)
                } else {
                    (!in_inject_rids_pair || core_needs_pipe)
                        && pipe_buf
                            .front()
                            .is_some_and(|f| f.is_first && completed_order_seq >= f.dep_seq)
                };
                if can_drain_pipe {
                    let target_seq = pipe_buf.front().unwrap().pipe_seq;
                    let wire_len = pipe_buf.front().unwrap().wire_len;
                    let mut finished_frame = false;
                    let mut batch_bytes = 0usize;
                    while pipe_write_batch.len() < 16 {
                        let Some(front) = pipe_buf.front() else {
                            break;
                        };
                        if front.pipe_seq != target_seq {
                            break;
                        }
                        let f = pipe_buf.pop_front().unwrap();
                        let len = f.chunk.len();
                        pipe_buf_bytes = pipe_buf_bytes.saturating_sub(len);
                        batch_bytes += len;
                        if f.is_last {
                            finished_frame = true;
                        }
                        pipe_write_batch.push(f.chunk.clone());
                        pipe_drain_items.push(f);
                        if finished_frame {
                            break;
                        }
                    }
                    write_chunks_vectored_timed(
                        &mut uds_write,
                        &pipe_write_batch,
                        batch_bytes,
                        channel_id,
                        side,
                        StreamLane::Lane2Bulk,
                        &mut max_uds_write_ms,
                        &stats,
                    )
                    .await?;
                    pipe_write_batch.clear();
                    pipe_drain_items.clear();
                    if finished_frame {
                        in_progress_pipe_seq = None;
                        stats.record_inbound(StreamLane::Lane2Bulk as usize, wire_len);
                        completed_pipe_seq = target_seq;
                    } else {
                        in_progress_pipe_seq = Some(target_seq);
                    }
                    continue;
                }
                break;
            }

            if core_closed && pending_core_hdr.is_none() && in_inject_rids_pair {
                in_inject_rids_pair = false;
                continue;
            }

            let can_recv_core =
                pending_core_hdr.is_none() && !core_closed && in_progress_pipe_seq.is_none();
            let core_needs_pipe = pending_core_hdr
                .as_ref()
                .is_some_and(|hdr| completed_pipe_seq < hdr.dep_seq);
            let can_recv_pipe = !pipe_closed
                && (in_progress_pipe_seq.is_some()
                    || core_needs_pipe
                    || pipe_buf_bytes < PIPE_INBOUND_MAX_BYTES);

            if !can_recv_core && !can_recv_pipe {
                break;
            }

            tokio::select! {
                biased;
                hdr_res = core_reader.read_next_header(&mut core_recv), if can_recv_core => {
                    match hdr_res? {
                        Some(hdr) => {
                            let parsed = parse_core_header(&hdr, &mut expected_core_seq)?;
                            if completed_pipe_seq >= parsed.dep_seq {
                                pending_core_hdr = Some(parsed);
                            } else {
                                stats.barrier_waits.fetch_add(1, Ordering::Relaxed);
                                dep_pipe_wait_since = Some(Instant::now());
                                pending_core_hdr = Some(parsed);
                            }
                        }
                        None => {
                            core_closed = true;
                            in_inject_rids_pair = false;
                        }
                    }
                }
                maybe_pipe = pipe_rx.recv(), if can_recv_pipe => {
                    match maybe_pipe {
                        Some(f) => {
                            if f.is_first && (f.dep_seq > completed_order_seq || in_inject_rids_pair) {
                                stats.barrier_waits.fetch_add(1, Ordering::Relaxed);
                            }
                            pipe_buf_bytes += f.chunk.len();
                            pipe_buf.push_back(f);
                        }
                        None => {
                            pipe_closed = true;
                        }
                    }
                }
                _ = diag_tick.tick() => {
                    let snap = stats.snapshot();
                    let dt = last_diag_at.elapsed().as_secs_f64().max(0.001);
                    last_diag_at = Instant::now();
                    let d_out_pkts = snap.outbound[0].pkts.saturating_sub(prev_snap.outbound[0].pkts);
                    let d_out_bytes = snap.outbound[0].bytes.saturating_sub(prev_snap.outbound[0].bytes);
                    let d_in_pkts = snap.inbound[0].pkts.saturating_sub(prev_snap.inbound[0].pkts);
                    let d_in_bytes = snap.inbound[0].bytes.saturating_sub(prev_snap.inbound[0].bytes);
                    let d_pipe_bytes = snap.inbound[2].bytes.saturating_sub(prev_snap.inbound[2].bytes)
                        + snap.outbound[2].bytes.saturating_sub(prev_snap.outbound[2].bytes);
                    let d_vid_pkts = snap
                        .outbound_video
                        .pkts
                        .saturating_sub(prev_snap.outbound_video.pkts);
                    let d_vid_bytes = snap
                        .outbound_video
                        .bytes
                        .saturating_sub(prev_snap.outbound_video.bytes);
                    let d_buf_pkts = snap
                        .outbound_buffer
                        .pkts
                        .saturating_sub(prev_snap.outbound_buffer.pkts);
                    let d_buf_bytes = snap
                        .outbound_buffer
                        .bytes
                        .saturating_sub(prev_snap.outbound_buffer.bytes);
                    prev_snap = snap;

                    let cur_core_wait_us = stats.core_sem_wait_us.load(Ordering::Relaxed);
                    let cur_core_wait_cnt = stats.core_sem_wait_count.load(Ordering::Relaxed);
                    let cur_pipe_wait_us = stats.pipe_sem_wait_us.load(Ordering::Relaxed);
                    let cur_pipe_wait_cnt = stats.pipe_sem_wait_count.load(Ordering::Relaxed);
                    let cur_boost_cnt = stats.pipe_boost_count.load(Ordering::Relaxed);
                    let cur_wc_calls = stats.write_chunks_calls.load(Ordering::Relaxed);
                    let cur_wc_items = stats.write_chunks_items.load(Ordering::Relaxed);
                    let cur_wv_calls = stats.uds_writev_calls.load(Ordering::Relaxed);
                    let cur_wv_slices = stats.uds_writev_slices.load(Ordering::Relaxed);

                    let d_core_wait_us = cur_core_wait_us.saturating_sub(prev_core_wait_us);
                    let d_core_wait_cnt = cur_core_wait_cnt.saturating_sub(prev_core_wait_cnt);
                    let d_pipe_wait_us = cur_pipe_wait_us.saturating_sub(prev_pipe_wait_us);
                    let d_pipe_wait_cnt = cur_pipe_wait_cnt.saturating_sub(prev_pipe_wait_cnt);
                    let d_boost_cnt = cur_boost_cnt.saturating_sub(prev_boost_cnt);
                    let d_wc_calls = cur_wc_calls.saturating_sub(prev_wc_calls);
                    let d_wc_items = cur_wc_items.saturating_sub(prev_wc_items);
                    let d_wv_calls = cur_wv_calls.saturating_sub(prev_wv_calls);
                    let d_wv_slices = cur_wv_slices.saturating_sub(prev_wv_slices);

                    prev_core_wait_us = cur_core_wait_us;
                    prev_core_wait_cnt = cur_core_wait_cnt;
                    prev_pipe_wait_us = cur_pipe_wait_us;
                    prev_pipe_wait_cnt = cur_pipe_wait_cnt;
                    prev_boost_cnt = cur_boost_cnt;
                    prev_wc_calls = cur_wc_calls;
                    prev_wc_items = cur_wc_items;
                    prev_wv_calls = cur_wv_calls;
                    prev_wv_slices = cur_wv_slices;

                    let wc_batch_avg = if d_wc_calls > 0 {
                        d_wc_items as f64 / d_wc_calls as f64
                    } else {
                        0.0
                    };
                    let wv_batch_avg = if d_wv_calls > 0 {
                        d_wv_slices as f64 / d_wv_calls as f64
                    } else {
                        0.0
                    };
                    let outbound_queue_max_us = stats.take_outbound_queue_max_us();
                    let max_quic_ms = stats.take_max_quic_write_ms();
                    let wait_ms = dep_pipe_wait_since.map_or(0, |t| t.elapsed().as_millis() as u64);
                    let out_mbps = (d_out_bytes as f64 * 8.0) / (dt * 1_000_000.0);
                    let in_mbps = (d_in_bytes as f64 * 8.0) / (dt * 1_000_000.0);
                    let vid_mbps = (d_vid_bytes as f64 * 8.0) / (dt * 1_000_000.0);
                    let buf_mbps = (d_buf_bytes as f64 * 8.0) / (dt * 1_000_000.0);

                    if wait_ms >= SLOW_IO_WARN_MS as u64 {
                        warn!(
                            channel_id,
                            side,
                            out_mbps = format_args!("{out_mbps:.2}"),
                            in_mbps = format_args!("{in_mbps:.2}"),
                            vid_mbps = format_args!("{vid_mbps:.2}"),
                            buf_mbps = format_args!("{buf_mbps:.2}"),
                            out_pkts = d_out_pkts,
                            in_pkts = d_in_pkts,
                            vid_pkts = d_vid_pkts,
                            buf_pkts = d_buf_pkts,
                            pipe_buf_len = pipe_buf.len(),
                            pipe_buf_bytes,
                            dep_pipe_wait_ms = wait_ms,
                            max_uds_write_ms,
                            max_quic_write_ms = max_quic_ms,
                            outbound_queue_max_us,
                            core_sem_wait_us = d_core_wait_us,
                            core_sem_wait_count = d_core_wait_cnt,
                            pipe_sem_wait_us = d_pipe_wait_us,
                            pipe_sem_wait_count = d_pipe_wait_cnt,
                            pipe_boost_count = d_boost_cnt,
                            write_chunks_batch = format_args!("{wc_batch_avg:.2}"),
                            uds_writev_batch = format_args!("{wv_batch_avg:.2}"),
                            "bridge_v2 barrier wait stall detected"
                        );
                    } else if d_out_pkts > 0 || d_in_pkts > 0 || d_pipe_bytes > 0 || !pipe_buf.is_empty() {
                        debug!(
                            channel_id,
                            side,
                            out_mbps = format_args!("{out_mbps:.2}"),
                            in_mbps = format_args!("{in_mbps:.2}"),
                            vid_mbps = format_args!("{vid_mbps:.2}"),
                            buf_mbps = format_args!("{buf_mbps:.2}"),
                            out_pkts = d_out_pkts,
                            in_pkts = d_in_pkts,
                            vid_pkts = d_vid_pkts,
                            buf_pkts = d_buf_pkts,
                            max_uds_write_ms,
                            max_quic_write_ms = max_quic_ms,
                            outbound_queue_max_us,
                            core_sem_wait_us = d_core_wait_us,
                            core_sem_wait_count = d_core_wait_cnt,
                            pipe_sem_wait_us = d_pipe_wait_us,
                            pipe_sem_wait_count = d_pipe_wait_cnt,
                            pipe_boost_count = d_boost_cnt,
                            write_chunks_batch = format_args!("{wc_batch_avg:.2}"),
                            uds_writev_batch = format_args!("{wv_batch_avg:.2}"),
                            pipe_buf_len = pipe_buf.len(),
                            "bridge_v2 throughput & latency diag"
                        );
                    }
                    max_uds_write_ms = 0;
                }
            }
        }

        if pending_core_hdr.is_some()
            || in_progress_pipe_seq.is_some()
            || !pipe_buf.is_empty()
            || core_reader.buffered_bytes() > 0
        {
            bail!(
                "Phase 2 inbound stream ended with incomplete state (pending_core={}, in_progress_pipe={:?}, buffered_pipe_chunks={}, buffered_core_bytes={})",
                pending_core_hdr.is_some(),
                in_progress_pipe_seq,
                pipe_buf.len(),
                core_reader.buffered_bytes()
            );
        }
        let _ = uds_write.shutdown().await;
        Ok::<(), anyhow::Error>(())
    };

    tokio::try_join!(pipe_reader, reassembler)?;
    Ok(())
}

/// Bridge one UDS connection across 2 priority-controlled QUIC streams per direction (Option A:
/// Ordered Core on `Lane0Control` + Async Pipe on `Lane2Bulk`) with zero-copy cut-through streaming.
///
/// Set `is_server_side = true` on the `waypipe server` side (where UDS emits the initial 16-byte
/// handshake header) and `false` on the `waypipe client` side (where QUIC emits that header to UDS).
pub async fn bridge_uds_and_quic_v2(
    uds: UnixStream,
    core_lane: QuicBiStream,
    pipe_lane: QuicBiStream,
    is_server_side: bool,
) -> Result<BridgeV2Stats> {
    bridge_uds_and_quic_v2_with_control(
        uds,
        core_lane,
        pipe_lane,
        is_server_side,
        0,
        Arc::new(AtomicUsize::new(DEFAULT_BULK_THRESHOLD_BYTES)),
        None,
    )
    .await
}

/// Bridge one UDS connection across Ordered Core and Async Pipe QUIC streams with live priority control.
#[allow(clippy::too_many_arguments)]
pub async fn bridge_uds_and_quic_v2_with_control(
    uds: UnixStream,
    core_lane: QuicBiStream,
    pipe_lane: QuicBiStream,
    is_server_side: bool,
    channel_id: u64,
    bulk_threshold_bytes: Arc<AtomicUsize>,
    lane_priorities: Option<watch::Receiver<[i32; 4]>>,
) -> Result<BridgeV2Stats> {
    bridge_uds_and_quic_v2_with_options(
        uds,
        core_lane,
        pipe_lane,
        is_server_side,
        channel_id,
        bulk_threshold_bytes,
        lane_priorities,
        BridgeV2Options::default(),
    )
    .await
}

/// Bridge one UDS connection across Ordered Core and Async Pipe QUIC streams with live priority control
/// and channel diagnostic options.
#[allow(clippy::too_many_arguments)]
pub async fn bridge_uds_and_quic_v2_with_options(
    uds: UnixStream,
    core_lane: QuicBiStream,
    pipe_lane: QuicBiStream,
    is_server_side: bool,
    channel_id: u64,
    _bulk_threshold_bytes: Arc<AtomicUsize>,
    lane_priorities: Option<watch::Receiver<[i32; 4]>>,
    options: BridgeV2Options,
) -> Result<BridgeV2Stats> {
    let (uds_read, uds_write) = uds.into_split();
    let (core_send, core_recv) = core_lane;
    let (pipe_send, pipe_recv) = pipe_lane;

    let stats = Arc::new(AtomicBridgeStats::default());

    tokio::try_join!(
        outbound_pump(
            uds_read,
            core_send,
            pipe_send,
            is_server_side,
            channel_id,
            lane_priorities,
            options,
            Arc::clone(&stats),
        ),
        inbound_pump(
            uds_write,
            core_recv,
            pipe_recv,
            is_server_side,
            channel_id,
            Arc::clone(&stats),
        ),
    )?;

    let summary = stats.snapshot();
    info!(
        channel_id,
        side = if is_server_side { "server" } else { "client" },
        out_core = summary.outbound[0].pkts,
        out_pipe = summary.outbound[2].pkts,
        in_core = summary.inbound[0].pkts,
        in_pipe = summary.inbound[2].pkts,
        out_vid_pkts = summary.outbound_video.pkts,
        out_vid_kb = summary.outbound_video.bytes / 1024,
        out_buf_pkts = summary.outbound_buffer.pkts,
        out_buf_kb = summary.outbound_buffer.bytes / 1024,
        barrier_waits = summary.barrier_waits,
        "Phase 2 Option A bridge channel completed"
    );
    Ok(summary)
}
