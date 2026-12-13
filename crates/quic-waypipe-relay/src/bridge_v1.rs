use anyhow::{Context, Result};
use bytes::BytesMut;
use quinn::{RecvStream, SendStream};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

/// Channel mode prefix byte for Phase 1 single-stream channels.
pub const MODE_SINGLE_STREAM: u8 = 0x01;

const V1_BUF_BYTES: usize = 64 * 1024;

/// Write the 9-byte Phase 1 channel registration header (`[0x01][channel_id: u64 LE]`).
pub async fn write_v1_channel_header(send: &mut SendStream, channel_id: u64) -> Result<()> {
    let mut buf = [0u8; 9];
    buf[0] = MODE_SINGLE_STREAM;
    buf[1..9].copy_from_slice(&channel_id.to_le_bytes());
    send.write_all(&buf)
        .await
        .context("failed to write Phase 1 channel header")?;
    Ok(())
}

/// Bridge one UDS connection to one bidirectional QUIC stream transparently (Phase 1)
/// using the default stream priority (`50`).
pub async fn bridge_uds_and_quic_v1(
    uds: UnixStream,
    quic_send: SendStream,
    quic_recv: RecvStream,
) -> Result<()> {
    bridge_uds_and_quic_v1_with_priority(uds, quic_send, quic_recv, 50).await
}

/// Bridge one UDS connection to one bidirectional QUIC stream transparently with an explicit priority.
pub async fn bridge_uds_and_quic_v1_with_priority(
    uds: UnixStream,
    mut quic_send: SendStream,
    mut quic_recv: RecvStream,
    priority: i32,
) -> Result<()> {
    let _ = quic_send.set_priority(priority);
    let (mut uds_read, mut uds_write) = uds.into_split();

    let uds_to_quic = async {
        let mut total = 0u64;
        let mut buf = BytesMut::with_capacity(V1_BUF_BYTES);
        loop {
            if buf.capacity() < V1_BUF_BYTES {
                buf.reserve(V1_BUF_BYTES);
            }
            let n = uds_read
                .read_buf(&mut buf)
                .await
                .context("UDS -> QUIC read failed")?;
            if n == 0 {
                break;
            }
            total += n as u64;
            let chunk = buf.split().freeze();
            quic_send
                .write_chunk(chunk)
                .await
                .context("UDS -> QUIC write failed")?;
        }
        let _ = quic_send.finish();
        Ok::<u64, anyhow::Error>(total)
    };

    let quic_to_uds = async {
        let mut total = 0u64;
        while let Some(chunk) = quic_recv
            .read_chunk(V1_BUF_BYTES, true)
            .await
            .context("QUIC -> UDS read failed")?
        {
            if chunk.bytes.is_empty() {
                continue;
            }
            uds_write
                .write_all(&chunk.bytes)
                .await
                .context("QUIC -> UDS write failed")?;
            total += chunk.bytes.len() as u64;
        }
        let _ = uds_write.shutdown().await;
        Ok::<u64, anyhow::Error>(total)
    };

    tokio::try_join!(uds_to_quic, quic_to_uds)?;
    Ok(())
}
