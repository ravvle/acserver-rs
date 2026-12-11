//! TCP framing: every TCP packet is a u16 little-endian length, then the
//! payload (docs/01 §1.3). Reading is `LengthDelimitedCodec` in the server's
//! connection code; this module frames outgoing packets.

use bytes::{BufMut, Bytes, BytesMut};

/// The largest client packet accepted; a longer declared length closes the
/// connection (docs/01 §1.3).
pub const MAX_TCP_RECV: usize = 2046;

/// Prepends the u16 little-endian length prefix to a payload. Clamps payloads
/// exceeding `u16::MAX` bytes so the length prefix and body never desync.
pub fn frame_tcp(payload: &[u8]) -> Bytes {
    let body = &payload[..payload.len().min(usize::from(u16::MAX))];
    let mut out = BytesMut::with_capacity(2 + body.len());
    out.put_u16_le(body.len() as u16);
    out.put_slice(body);
    out.freeze()
}
