//! Length-prefixed MessagePack framing: `[u32 LE length][rmp payload]`.

use crate::protocol::MAX_FRAME_LEN;
use serde::de::DeserializeOwned;
use serde::Serialize;
use std::io;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub async fn write_frame<T, W>(w: &mut W, msg: &T) -> io::Result<()>
where
    T: Serialize,
    W: AsyncWrite + Unpin,
{
    // Header and payload share a buffer, so a frame is one write.
    let mut frame = Vec::with_capacity(128);
    frame.extend_from_slice(&[0; 4]);
    rmp_serde::encode::write(&mut frame, msg)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let len = (frame.len() - 4) as u32;
    if len > MAX_FRAME_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame too large",
        ));
    }
    frame[..4].copy_from_slice(&len.to_le_bytes());
    w.write_all(&frame).await?;
    w.flush().await
}

/// Returns Ok(None) on clean EOF at a frame boundary.
///
/// Not cancellation safe: dropping this future loses any header or payload
/// bytes already consumed. When selecting against other work, retain and poll
/// the same future until completion, or discard the connection on cancellation.
pub async fn read_frame<T, R>(r: &mut R) -> io::Result<Option<T>>
where
    T: DeserializeOwned,
    R: AsyncRead + Unpin,
{
    let mut len_buf = [0u8; 4];
    match r.read_exact(&mut len_buf).await {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = u32::from_le_bytes(len_buf);
    if len > MAX_FRAME_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame too large",
        ));
    }
    let mut payload = vec![0u8; len as usize];
    r.read_exact(&mut payload).await?;
    rmp_serde::from_slice(&payload)
        .map(Some)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}
