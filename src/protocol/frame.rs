use bytes::{BufMut, Bytes, BytesMut};

/// Longest stream_id the one-byte length prefix can carry. The client reader
/// rejects longer ids, so none should ever reach the encoder.
pub const MAX_STREAM_ID_BYTES: usize = u8::MAX as usize;

/// Encode a binary frame with the stream-ID header for sending to the client.
///
/// Wire format:
///   [id_len: 1 byte] [stream_id: id_len bytes UTF-8] [pcm_payload: remaining]
///
/// Returns `None` if the stream_id does not fit the length prefix: such a
/// frame could not be decoded by the client.
#[inline]
pub fn encode_binary_frame(stream_id: &str, pcm_payload: &[u8]) -> Option<Bytes> {
    let id_bytes = stream_id.as_bytes();
    let id_len = u8::try_from(id_bytes.len()).ok()?;

    let mut buf = BytesMut::with_capacity(1 + id_bytes.len() + pcm_payload.len());
    buf.put_u8(id_len);
    buf.put_slice(id_bytes);
    buf.put_slice(pcm_payload);
    Some(buf.freeze())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(data: &[u8]) -> (&str, &[u8]) {
        let id_len = data[0] as usize;
        let sid = std::str::from_utf8(&data[1..1 + id_len]).unwrap();
        let pcm = &data[1 + id_len..];
        (sid, pcm)
    }

    #[test]
    fn roundtrip() {
        let pcm = vec![0u8; 1024];
        let encoded = encode_binary_frame("stream-42", &pcm).unwrap();
        let (sid, payload) = parse(&encoded);
        assert_eq!(sid, "stream-42");
        assert_eq!(payload.len(), 1024);
    }

    #[test]
    fn empty_stream_id() {
        let encoded = encode_binary_frame("", &[1, 2, 3]).unwrap();
        let (sid, payload) = parse(&encoded);
        assert_eq!(sid, "");
        assert_eq!(payload, &[1, 2, 3]);
    }

    #[test]
    fn empty_payload() {
        let encoded = encode_binary_frame("s1", &[]).unwrap();
        let (sid, payload) = parse(&encoded);
        assert_eq!(sid, "s1");
        assert!(payload.is_empty());
    }

    #[test]
    fn longest_id_roundtrips_and_longer_is_refused() {
        let longest = format!("a{}", "é".repeat(127));
        assert_eq!(longest.len(), MAX_STREAM_ID_BYTES);
        let encoded = encode_binary_frame(&longest, &[1, 2]).unwrap();
        assert_eq!(parse(&encoded), (longest.as_str(), &[1u8, 2][..]));

        assert!(encode_binary_frame(&"é".repeat(128), &[1, 2]).is_none());
    }

    #[test]
    fn header_layout() {
        let encoded = encode_binary_frame("ab", &[0xff, 0xee]).unwrap();
        // 1 byte id_len, 2 bytes id, 2 bytes payload
        assert_eq!(encoded.len(), 5);
        assert_eq!(encoded[0], 2);
        assert_eq!(&encoded[1..3], b"ab");
        assert_eq!(&encoded[3..5], &[0xff, 0xee]);
    }
}
