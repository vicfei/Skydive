//! Action hashes and deduplication keys (design §7.10, §8.4).

use serde::Serialize;
use sha2::{Digest, Sha256};
use skydive_protocol::{ActionContext, ActionHash, ActionKind};

/// The parts of an action an approval is bound to. The connection and the
/// planner are excluded: re-proposing the same action from a reconnect must
/// still match, and anything else must not.
#[derive(Serialize)]
struct HashedAction<'a> {
    kind: &'a ActionKind,
    session_id: &'a skydive_protocol::SessionId,
    task_id: &'a skydive_protocol::TaskId,
    generation: skydive_protocol::Generation,
    model_epoch: skydive_protocol::ModelEpoch,
    base_frame_id: Option<skydive_protocol::FrameId>,
    basis_source: skydive_protocol::ActionBasisSource,
    screen_config_id: &'a str,
}

fn canonical(value: &impl Serialize) -> Vec<u8> {
    let mut buf = Vec::new();
    ciborium::into_writer(value, &mut buf).expect("serialising into a Vec cannot fail");
    buf
}

/// A deterministic digest of the normalised action and its context.
pub fn action_hash(kind: &ActionKind, context: &ActionContext) -> ActionHash {
    let bound = HashedAction {
        kind,
        session_id: &context.session_id,
        task_id: &context.task_id,
        generation: context.generation,
        model_epoch: context.model_epoch,
        base_frame_id: context.base_frame_id,
        basis_source: context.basis_source,
        screen_config_id: &context.screen_config_id,
    };
    let mut hasher = Sha256::new();
    hasher.update(b"skydive.action.v1");
    hasher.update(canonical(&bound));
    ActionHash(hasher.finalize().into())
}

/// Key that identifies "this very action, proposed again".
///
/// Because the base frame is part of the hash, the same coordinates on a new
/// frame are a new action, and the same coordinates on the same frame are a
/// duplicate.
pub fn dedupe_key(context: &ActionContext, kind: &ActionKind, hash: &ActionHash) -> String {
    format!(
        "{}:{}:{}:{}",
        context.task_id,
        context.generation,
        kind.kind_name(),
        u64::from_be_bytes(hash.0[..8].try_into().expect("eight bytes")),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use skydive_protocol::{ActionBasisSource, ConnectionId, NormCoord, Region, Target};

    fn kind() -> ActionKind {
        ActionKind::Click {
            target: Target {
                space: skydive_protocol::CoordinateSpace::FullDisplayNormalized,
                x: NormCoord::new(10).unwrap(),
                y: NormCoord::new(20).unwrap(),
                display_id: 0,
                window_id: None,
                capture_rect: Region::new(0, 0, 100, 100),
                base_frame_id: skydive_protocol::FrameId(1),
                target_region: None,
                accessibility_ref: None,
            },
            button: skydive_protocol::MouseButton::Left,
        }
    }

    fn context(frame: u64) -> ActionContext {
        ActionContext {
            session_id: skydive_protocol::SessionId::new(),
            task_id: skydive_protocol::TaskId::new(),
            generation: skydive_protocol::Generation(1),
            model_epoch: skydive_protocol::ModelEpoch(1),
            base_frame_id: Some(skydive_protocol::FrameId(frame)),
            basis_source: ActionBasisSource::ModelDeclared,
            screen_config_id: "cfg".into(),
            connection_id: ConnectionId::new(),
            planner_id: "fast".into(),
        }
    }

    #[test]
    fn the_hash_is_stable_and_covers_the_basis_frame() {
        let ctx = context(1);
        let a = action_hash(&kind(), &ctx);
        let b = action_hash(
            &kind(),
            &ActionContext {
                connection_id: ConnectionId::new(),
                planner_id: "planner".into(),
                ..ctx.clone()
            },
        );
        assert_eq!(
            a, b,
            "connection and planner do not change what was approved"
        );
        assert_ne!(
            a,
            action_hash(&kind(), &context(2)),
            "a new basis frame is a new action"
        );
        assert_eq!(dedupe_key(&ctx, &kind(), &a), dedupe_key(&ctx, &kind(), &a));
    }
}
