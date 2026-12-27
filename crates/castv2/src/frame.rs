//! CASTV2 wire format: a 4-byte big-endian length, then one protobuf `CastMessage`.
//! Public so that `fake-cast` uses the same types.

use std::io;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Largest frame body that the client reads or writes (ARCHITECTURE.md 3.4).
pub const MAX_FRAME: usize = 64 * 1024;

/// `CastMessage` of `cast_channel.proto` (proto2) of Chromium (REQ-ARC-004). The two enums are `int32` fields: the wire
/// format is the same, and an unknown value is not an error.
#[derive(Clone, PartialEq, prost::Message)]
pub struct CastMessage {
    /// 0: CASTV2_1_0.
    #[prost(int32, required, tag = "1")]
    pub protocol_version: i32,
    #[prost(string, required, tag = "2")]
    pub source_id: String,
    #[prost(string, required, tag = "3")]
    pub destination_id: String,
    #[prost(string, required, tag = "4")]
    pub namespace: String,
    /// 0: STRING (`payload_utf8`), 1: BINARY (`payload_binary`).
    #[prost(int32, required, tag = "5")]
    pub payload_type: i32,
    #[prost(string, optional, tag = "6")]
    pub payload_utf8: Option<String>,
    #[prost(bytes = "vec", optional, tag = "7")]
    pub payload_binary: Option<Vec<u8>>,
}

/// A string message (protocol version 0, payload type STRING).
pub fn text(source: &str, destination: &str, namespace: &str, payload: String) -> CastMessage {
    CastMessage {
        protocol_version: 0,
        source_id: source.to_owned(),
        destination_id: destination.to_owned(),
        namespace: namespace.to_owned(),
        payload_type: 0,
        payload_utf8: Some(payload),
        payload_binary: None,
    }
}

/// Reads one frame body. `read_exact` waits for the rest of a short read.
/// A length over [`MAX_FRAME`] is an error: the caller closes the connection.
pub async fn read_frame<R: AsyncRead + Unpin>(r: &mut R) -> io::Result<Vec<u8>> {
    let len = r.read_u32().await? as usize;
    if len > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("frame of {len} bytes is over the limit of {MAX_FRAME}"),
        ));
    }
    let mut body = vec![0; len];
    r.read_exact(&mut body).await?;
    Ok(body)
}

/// Encodes one frame: length prefix and body.
pub fn encode(msg: &CastMessage) -> Vec<u8> {
    let body = prost::Message::encode_to_vec(msg);
    let mut out = Vec::with_capacity(body.len() + 4);
    out.extend_from_slice(&(body.len() as u32).to_be_bytes());
    out.extend_from_slice(&body);
    out
}

/// Writes one frame. A body over [`MAX_FRAME`] is refused.
pub async fn write_frame<W: AsyncWrite + Unpin>(w: &mut W, msg: &CastMessage) -> io::Result<()> {
    let bytes = encode(msg);
    if bytes.len() - 4 > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("frame of {} bytes is over the limit", bytes.len() - 4),
        ));
    }
    w.write_all(&bytes).await?;
    w.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn round_trip() -> io::Result<()> {
        let msg = text("a", "b", "ns", "{}".into());
        let bytes = encode(&msg);
        let body = read_frame(&mut bytes.as_slice()).await?;
        assert_eq!(
            <CastMessage as prost::Message>::decode(body.as_slice()).ok(),
            Some(msg)
        );
        Ok(())
    }

    /// The bytes of the field numbers and types of `cast_channel.proto`. A required field is also there with value 0.
    #[test]
    fn arc_004_wire_format_of_cast_message() {
        let mut msg = text("s", "r", "n", "{}".into());
        msg.payload_binary = Some(vec![0, 255]);
        let want = b"\x08\x00\x12\x01s\x1a\x01r\x22\x01n\x28\x00\x32\x02{}\x3a\x02\x00\xff";
        assert_eq!(encode(&msg)[..4], (want.len() as u32).to_be_bytes());
        assert_eq!(&encode(&msg)[4..], want);
        assert_eq!(prost::Message::decode(&want[..]).ok(), Some(msg));
    }

    #[tokio::test]
    async fn over_limit_is_an_error() {
        let header = ((MAX_FRAME + 1) as u32).to_be_bytes();
        let err = read_frame(&mut header.as_slice())
            .await
            .err()
            .map(|e| e.kind());
        assert_eq!(err, Some(io::ErrorKind::InvalidData));
    }
}
