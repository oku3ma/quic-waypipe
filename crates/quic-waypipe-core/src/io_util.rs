use std::io;

use tokio::io::{AsyncRead, AsyncReadExt};

/// Read `buf.len()` bytes, returning `Ok(false)` on clean EOF at byte 0.
pub async fn read_exact_or_eof<R: AsyncRead + Unpin>(
    reader: &mut R,
    buf: &mut [u8],
) -> io::Result<bool> {
    let mut filled = 0usize;
    while filled < buf.len() {
        let n = reader.read(&mut buf[filled..]).await?;
        if n == 0 {
            if filled == 0 {
                return Ok(false);
            }
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "unexpected EOF while reading fixed-size buffer",
            ));
        }
        filled += n;
    }
    Ok(true)
}
