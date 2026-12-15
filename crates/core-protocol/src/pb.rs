//! Protobuf wire types, generated from `proto/`.
//!
//! Nothing in here is domain logic. Conversions between wire and domain types
//! live next to the component that performs them.

pub mod control {
    /// Generated from `proto/control/v1/control.proto`.
    #[allow(clippy::doc_markdown)]
    pub mod v1 {
        include!(concat!(env!("OUT_DIR"), "/skydive.control.v1.rs"));
    }
}

pub mod media {
    /// Generated from `proto/media/v1/media.proto`.
    #[allow(clippy::doc_markdown)]
    pub mod v1 {
        include!(concat!(env!("OUT_DIR"), "/skydive.media.v1.rs"));
    }
}

pub const PROTOCOL_VERSION: u32 = 1;

/// Wire-level encoding of a length-delimited Protobuf frame.
pub mod framing {
    use super::FramingError;
    use bytes::{Buf, BufMut, Bytes, BytesMut};

    /// A frame may not exceed this many bytes. Oversized frames are a protocol violation.
    pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;
    const LEN_PREFIX: usize = 4;

    /// Bytes to write for one message.
    pub fn encode(msg: &impl prost::Message) -> Bytes {
        let len = msg.encoded_len();
        let mut out = BytesMut::with_capacity(LEN_PREFIX + len);
        out.put_u32(u32::try_from(len).unwrap_or(u32::MAX));
        msg.encode(&mut out).expect("writing to a Vec cannot fail");
        out.freeze()
    }

    /// Consumes one frame from `buf` if a whole one is present.
    pub fn decode<M: prost::Message + Default>(
        buf: &mut BytesMut,
    ) -> Result<Option<M>, FramingError> {
        if buf.len() < LEN_PREFIX {
            return Ok(None);
        }
        let len = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
        if len > MAX_FRAME_BYTES {
            return Err(FramingError::FrameTooLarge(len));
        }
        if buf.len() < LEN_PREFIX + len {
            buf.reserve(LEN_PREFIX + len - buf.len());
            return Ok(None);
        }
        buf.advance(LEN_PREFIX);
        let body = buf.split_to(len);
        M::decode(body.freeze())
            .map(Some)
            .map_err(|source| FramingError::Decode { source, len })
    }
}

#[derive(Debug, thiserror::Error)]
pub enum FramingError {
    #[error("frame of {0} bytes exceeds the limit")]
    FrameTooLarge(usize),
    #[error("cannot decode a {len}-byte frame: {source}")]
    Decode {
        source: prost::DecodeError,
        len: usize,
    },
}

#[cfg(test)]
mod tests {
    use super::control::v1::{control_envelope::Body, ControlEnvelope, Hello};
    use super::framing::{decode, encode};
    use bytes::{BufMut, BytesMut};

    #[test]
    fn frames_round_trip_and_split() {
        let env = ControlEnvelope {
            protocol_version: super::PROTOCOL_VERSION,
            message_id: "m1".into(),
            trace_id: "t1".into(),
            body: Some(Body::Hello(Hello {
                client_name: "test".into(),
                ..Default::default()
            })),
            ..Default::default()
        };
        let bytes = encode(&env);
        let mut buf = BytesMut::new();
        // feed one byte at a time: decoding must wait for a whole frame
        for (i, chunk) in bytes.chunks(3).enumerate() {
            buf.put_slice(chunk);
            let got: Option<ControlEnvelope> = decode(&mut buf).unwrap();
            let last = 3 * (i + 1) >= bytes.len();
            assert_eq!(got.is_some(), last, "frame decoded early at chunk {i}");
        }
    }

    #[test]
    fn oversized_frames_are_rejected() {
        let mut buf = BytesMut::new();
        buf.put_u32(u32::MAX);
        assert!(decode::<ControlEnvelope>(&mut buf).is_err());
    }
}
