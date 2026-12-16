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

pub mod access {
    //! Who may send what (design §12.3).
    //!
    //! The message is shared; the permissions are not. A connection's role
    //! comes from the socket it was accepted on, never from anything it says,
    //! and these functions are the whole of the whitelist.

    use super::control::v1::control_envelope::Body;
    use super::control::v1::ConnectionRole;

    /// The name of the body an envelope carries, as the log and errors spell it.
    pub fn body_name(body: &Body) -> &'static str {
        match body {
            Body::Hello(_) => "hello",
            Body::Capabilities(_) => "capabilities",
            Body::StartTask(_) => "start_task",
            Body::CancelTask(_) => "cancel_task",
            Body::ModelOutput(_) => "model_output",
            Body::ActionDecision(_) => "action_decision",
            Body::StateSnapshot(_) => "state_snapshot",
            Body::ApprovalRequest(_) => "approval_request",
            Body::ApprovalDecision(_) => "approval_decision",
            Body::Heartbeat(_) => "heartbeat",
            Body::Error(_) => "error",
            Body::EventBatch(_) => "event_batch",
            Body::ResumeTask(_) => "resume_task",
        }
    }

    /// May a connection accepted as `role` send this body to the core?
    pub fn may_send(role: ConnectionRole, body: &Body) -> bool {
        match body {
            Body::Hello(_) | Body::Capabilities(_) | Body::Heartbeat(_) | Body::Error(_) => {
                matches!(
                    role,
                    ConnectionRole::Ui | ConnectionRole::Model | ConnectionRole::Executor
                )
            }
            Body::StartTask(_)
            | Body::CancelTask(_)
            | Body::ResumeTask(_)
            | Body::ApprovalDecision(_) => role == ConnectionRole::Ui,
            Body::ModelOutput(_) => role == ConnectionRole::Model,
            // only the core sends these
            Body::ApprovalRequest(_)
            | Body::ActionDecision(_)
            | Body::StateSnapshot(_)
            | Body::EventBatch(_) => false,
        }
    }

    /// May the core send this body to a connection accepted as `role`?
    pub fn may_receive(role: ConnectionRole, body: &Body) -> bool {
        match body {
            Body::Hello(_) | Body::Capabilities(_) | Body::Heartbeat(_) | Body::Error(_) => {
                matches!(
                    role,
                    ConnectionRole::Ui | ConnectionRole::Model | ConnectionRole::Executor
                )
            }
            Body::ApprovalRequest(_) => role == ConnectionRole::Ui,
            // what a model is told about its own suggestions is a batch too (§6.1)
            Body::EventBatch(_) => matches!(role, ConnectionRole::Ui | ConnectionRole::Model),
            Body::ActionDecision(_) | Body::StateSnapshot(_) => {
                matches!(role, ConnectionRole::Ui | ConnectionRole::Executor)
            }
            // these come from a peer, never from the core
            Body::StartTask(_)
            | Body::CancelTask(_)
            | Body::ResumeTask(_)
            | Body::ApprovalDecision(_)
            | Body::ModelOutput(_) => false,
        }
    }
}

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

#[cfg(test)]
mod access_tests {
    use super::access::{body_name, may_receive, may_send};
    use super::control::v1::control_envelope::Body;
    use super::control::v1::ConnectionRole::{Executor, Model, Ui, Unspecified};
    use super::control::v1::*;

    fn every_body() -> Vec<Body> {
        vec![
            Body::Hello(Hello::default()),
            Body::Capabilities(CapabilityReport::default()),
            Body::StartTask(StartTask::default()),
            Body::CancelTask(CancelTask::default()),
            Body::ModelOutput(ModelOutputBatch::default()),
            Body::ActionDecision(ActionDecision::default()),
            Body::StateSnapshot(StateSnapshot::default()),
            Body::ApprovalRequest(ApprovalRequest::default()),
            Body::ApprovalDecision(ApprovalDecision::default()),
            Body::Heartbeat(Heartbeat::default()),
            Body::Error(ErrorMessage::default()),
            Body::EventBatch(EventBatch::default()),
            Body::ResumeTask(ResumeTask::default()),
        ]
    }

    #[test]
    fn the_whitelist_is_the_table_of_the_design() {
        let sends = |body: &Body| {
            (
                may_send(Ui, body),
                may_send(Model, body),
                may_send(Executor, body),
            )
        };
        let both = (true, true, true);
        let none = (false, false, false);
        for body in every_body() {
            let got = sends(&body);
            let want = match body_name(&body) {
                "hello" | "capabilities" | "heartbeat" | "error" => both,
                "start_task" | "cancel_task" | "resume_task" | "approval_decision" => {
                    (true, false, false)
                }
                "model_output" => (false, true, false),
                _ => none,
            };
            assert_eq!(got, want, "{}", body_name(&body));
        }
    }

    #[test]
    fn what_the_core_publishes_reaches_only_those_it_is_for() {
        let receives = |body: &Body| {
            (
                may_receive(Ui, body),
                may_receive(Model, body),
                may_receive(Executor, body),
            )
        };
        assert_eq!(
            receives(&Body::ApprovalRequest(ApprovalRequest::default())),
            (true, false, false)
        );
        // a model's batches hold its own feedback, and nothing else (§6.1)
        assert_eq!(
            receives(&Body::EventBatch(EventBatch::default())),
            (true, true, false)
        );
        assert_eq!(
            receives(&Body::ResumeTask(ResumeTask::default())),
            (false, false, false)
        );
        assert_eq!(
            receives(&Body::StateSnapshot(StateSnapshot::default())),
            (true, false, true)
        );
        assert_eq!(
            receives(&Body::ActionDecision(ActionDecision::default())),
            (true, false, true)
        );
        // the core never commands itself
        assert!(!receives(&Body::StartTask(StartTask::default())).0);
        assert!(!receives(&Body::ModelOutput(ModelOutputBatch::default())).1);
    }

    #[test]
    fn a_connection_of_no_role_may_send_nothing() {
        for body in every_body() {
            assert!(!may_send(Unspecified, &body), "{}", body_name(&body));
            assert!(!may_receive(Unspecified, &body), "{}", body_name(&body));
        }
    }
}
