//! Identifiers (design §9.1).
//!
//! `UUIDv7` for entities, plain counters for sequences. String identifiers that
//! come from outside are length-limited where they enter the core; these
//! newtypes are only ever produced by the core itself.

use serde::{Deserialize, Serialize};
use std::fmt;
use uuid::Uuid;

macro_rules! uuid_ids {
    ($($name:ident),* $(,)?) => {
        $(
            /// A time-ordered identifier allocated by the core.
            #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
            #[serde(transparent)]
            pub struct $name(pub Uuid);

            impl $name {
                pub fn new() -> Self {
                    Self(Uuid::now_v7())
                }
            }

            impl Default for $name {
                fn default() -> Self {
                    Self::new()
                }
            }

            impl fmt::Display for $name {
                fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    self.0.fmt(f)
                }
            }

            impl From<Uuid> for $name {
                fn from(value: Uuid) -> Self {
                    Self(value)
                }
            }
        )*
    };
}

uuid_ids!(
    SessionId,
    TaskId,
    ActionId,
    EventId,
    ApprovalId,
    PermitId,
    ConnectionId,
    TraceId,
);

macro_rules! counter_ids {
    ($($name:ident = $ty:ty),* $(,)?) => {
        $(
            /// A monotonic counter within its scope (session, task or connection).
            #[derive(
                Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord,
                Serialize, Deserialize, Default,
            )]
            #[serde(transparent)]
            pub struct $name(pub $ty);

            impl From<$ty> for $name {
                fn from(value: $ty) -> Self {
                    Self(value)
                }
            }

            impl $name {
                pub fn next(self) -> Self {
                    Self(self.0 + 1)
                }
            }

            impl fmt::Display for $name {
                fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    write!(f, "{}", self.0)
                }
            }
        )*
    };
}

counter_ids!(
    FrameId = u64,
    AudioSeq = u64,
    Generation = u64,
    ModelEpoch = u64,
    EventSeq = u64,
    ActionSeq = u64,
    MediaSeq = u64,
);

/// Longest identifier string accepted from outside the core.
pub const MAX_EXTERNAL_ID_LEN: usize = 128;

/// Rejects empty or oversized identifiers coming from a peer.
pub fn external_id_is_valid(id: &str) -> bool {
    !id.is_empty() && id.len() <= MAX_EXTERNAL_ID_LEN && !id.chars().any(char::is_control)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uuid_ids_are_time_ordered_and_round_trip() {
        let a = ActionId::new();
        std::thread::sleep(std::time::Duration::from_millis(2));
        let b = ActionId::new();
        assert!(a < b);
        let text = serde_json::to_string(&a).unwrap();
        assert!(text.contains(a.0.to_string().as_str()));
    }

    #[test]
    fn external_ids_are_bounded() {
        assert!(external_id_is_valid("abc"));
        assert!(!external_id_is_valid(""));
        assert!(!external_id_is_valid(&"x".repeat(MAX_EXTERNAL_ID_LEN + 1)));
        assert!(!external_id_is_valid("a\nb"));
    }
}
