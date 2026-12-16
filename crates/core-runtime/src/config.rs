//! Core policy and timing (design §20).

use skydive_action::{KeyPolicy, RiskPolicy};
use skydive_protocol::ProposalLimits;

/// Everything the core needs to know that is not a message.
#[derive(Debug, Clone)]
pub struct CoreConfig {
    pub policy_version: String,
    /// How long a permit stays valid after it is issued.
    pub permit_ttl_ms: u64,
    /// How long an action may wait for its permit before it expires.
    pub action_ttl_ms: u64,
    /// How long the user has to answer an approval. Never auto-approved.
    pub approval_ttl_ms: u64,
    /// How long the core waits for a post-action frame before calling the effect unknown.
    pub observation_timeout_ms: u64,
    pub max_basis_age_ms: u64,
    pub max_inferred_basis_age_ms: u64,
    /// An ordinary frame older than this when it would be sent is not sent. A late keyframe goes, flagged (design §5.6).
    pub max_frame_age_ms: u64,
    /// Frames per second the capture driver produces on its own.
    pub capture_fps: f64,
    /// The ceiling for ordinary frames offered to the model per second. Keyframes are never held to it (design §5.5).
    pub max_model_fps: f64,
    /// How many ordinary frames may wait for the model. A slower model sees
    /// the newest ones; the rest are dropped and counted.
    pub model_frame_queue: usize,
    /// How often the actor retries a write that storage could not accept.
    pub storage_retry_ms: u64,
    /// Authoritative events held in memory while storage is unavailable. Beyond this, a gap is recorded.
    pub outbox_cap: usize,
    pub risk: RiskPolicy,
    pub keys: KeyPolicy,
    pub limits: ProposalLimits,
    /// Whether a model's own claim of success may end an action as `Succeeded`.
    pub accept_model_claimed_success: bool,
}

impl Default for CoreConfig {
    fn default() -> Self {
        Self {
            policy_version: "p0-2026-12-16".to_owned(),
            permit_ttl_ms: 500,
            action_ttl_ms: 2_000,
            approval_ttl_ms: 30_000,
            observation_timeout_ms: 500,
            max_basis_age_ms: 1_000,
            max_inferred_basis_age_ms: 400,
            max_frame_age_ms: 1_000,
            capture_fps: 10.0,
            max_model_fps: 10.0,
            model_frame_queue: 2,
            storage_retry_ms: 20,
            outbox_cap: 4_096,
            risk: RiskPolicy::default(),
            keys: KeyPolicy::first_release(),
            limits: ProposalLimits::default(),
            accept_model_claimed_success: false,
        }
    }
}
