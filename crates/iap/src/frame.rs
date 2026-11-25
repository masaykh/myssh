//! IAP relay subprotocol framing (`relay.tunnel.cloudproxy.app`).
//!
//! Mirrors googlecloudsdk/api_lib/compute/iap_tunnel_websocket_utils.py.
//! All integers are big-endian; every frame starts with a u16 tag.

pub const SUBPROTOCOL_NAME: &str = "relay.tunnel.cloudproxy.app";
pub const MAX_DATA_FRAME_SIZE: usize = 16384;

pub const TAG_CONNECT_SUCCESS_SID: u16 = 0x0001;
pub const TAG_RECONNECT_SUCCESS_ACK: u16 = 0x0002;
pub const TAG_DATA: u16 = 0x0004;
pub const TAG_ACK: u16 = 0x0007;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Frame {
    ConnectSuccessSid(Vec<u8>),
    ReconnectSuccessAck(u64),
    Data(Vec<u8>),
    Ack(u64),
    /// Unknown tag: ignored by the receiver (forward compatibility).
    Unknown(u16),
}

#[derive(Debug, PartialEq, Eq)]
pub enum DecodeError {
    Incomplete,
}

pub fn encode_data(payload: &[u8]) -> Vec<u8> {
    debug_assert!(payload.len() <= MAX_DATA_FRAME_SIZE);
    let mut v = Vec::with_capacity(6 + payload.len());
    v.extend_from_slice(&TAG_DATA.to_be_bytes());
    v.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    v.extend_from_slice(payload);
    v
}

pub fn encode_ack(bytes: u64) -> Vec<u8> {
    let mut v = Vec::with_capacity(10);
    v.extend_from_slice(&TAG_ACK.to_be_bytes());
    v.extend_from_slice(&bytes.to_be_bytes());
    v
}

fn u16_at(b: &[u8]) -> Result<u16, DecodeError> {
    b.get(..2).map(|s| u16::from_be_bytes([s[0], s[1]])).ok_or(DecodeError::Incomplete)
}
fn u32_at(b: &[u8]) -> Result<u32, DecodeError> {
    b.get(..4).map(|s| u32::from_be_bytes(s.try_into().unwrap())).ok_or(DecodeError::Incomplete)
}
fn u64_at(b: &[u8]) -> Result<u64, DecodeError> {
    b.get(..8).map(|s| u64::from_be_bytes(s.try_into().unwrap())).ok_or(DecodeError::Incomplete)
}

/// Decode one frame from the start of `buf`; returns the frame and bytes consumed.
pub fn decode(buf: &[u8]) -> Result<(Frame, usize), DecodeError> {
    let tag = u16_at(buf)?;
    let rest = &buf[2..];
    match tag {
        TAG_CONNECT_SUCCESS_SID | TAG_DATA => {
            let len = u32_at(rest)? as usize;
            let body = rest.get(4..4 + len).ok_or(DecodeError::Incomplete)?.to_vec();
            let f = if tag == TAG_DATA { Frame::Data(body) } else { Frame::ConnectSuccessSid(body) };
            Ok((f, 2 + 4 + len))
        }
        TAG_RECONNECT_SUCCESS_ACK => Ok((Frame::ReconnectSuccessAck(u64_at(rest)?), 10)),
        TAG_ACK => Ok((Frame::Ack(u64_at(rest)?), 10)),
        other => Ok((Frame::Unknown(other), buf.len())),
    }
}

/// Decode every frame in a websocket message (a message normally holds exactly one).
pub fn decode_all(mut buf: &[u8]) -> Result<Vec<Frame>, DecodeError> {
    let mut out = Vec::new();
    while !buf.is_empty() {
        let (f, n) = decode(buf)?;
        out.push(f);
        buf = &buf[n..];
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_roundtrip() {
        let enc = encode_data(b"hello");
        assert_eq!(&enc[..6], &[0, 4, 0, 0, 0, 5]);
        assert_eq!(decode(&enc).unwrap(), (Frame::Data(b"hello".to_vec()), 11));
    }

    #[test]
    fn ack_roundtrip() {
        let enc = encode_ack(0x0102_0304_0506_0708);
        assert_eq!(enc, vec![0, 7, 1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(decode(&enc).unwrap(), (Frame::Ack(0x0102_0304_0506_0708), 10));
    }

    #[test]
    fn sid_and_multiple() {
        let mut buf = vec![0, 1, 0, 0, 0, 3, b'a', b'b', b'c'];
        buf.extend(encode_data(b"x"));
        let frames = decode_all(&buf).unwrap();
        assert_eq!(frames, vec![Frame::ConnectSuccessSid(b"abc".to_vec()), Frame::Data(b"x".to_vec())]);
    }

    #[test]
    fn incomplete() {
        assert_eq!(decode(&[0]), Err(DecodeError::Incomplete));
        assert_eq!(decode(&[0, 4, 0, 0, 0, 9, 1]), Err(DecodeError::Incomplete));
    }
}
