//! Telemetry: lossy by design (design §10.2).
//!
//! Nothing here is ever used to decide what the core does. These numbers tell
//! you how the system behaved; the authoritative event log tells you what it
//! did.

use parking_lot::Mutex;
use serde::Serialize;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::Duration;

/// The latencies the design requires to be kept apart (design §14.2, §15.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Metric {
    /// Stimulus to the real OS dispatch.
    VisualReaction,
    /// Frame sent to a complete proposal.
    ModelDecision,
    /// Complete proposal to L2.
    ProposalToDispatch,
    /// Permit transaction begin to acknowledged, fsync included.
    Audit,
    /// Permit handed over to the final gate read (L2).
    PermitToL2,
    /// From a frame being captured to it being sent to the model.
    FrameAgeAtSend,
}

impl Metric {
    pub const ALL: &'static [Metric] = &[
        Metric::VisualReaction,
        Metric::ModelDecision,
        Metric::ProposalToDispatch,
        Metric::Audit,
        Metric::PermitToL2,
        Metric::FrameAgeAtSend,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Metric::VisualReaction => "visual_reaction",
            Metric::ModelDecision => "model_decision",
            Metric::ProposalToDispatch => "proposal_to_dispatch",
            Metric::Audit => "audit",
            Metric::PermitToL2 => "permit_to_l2",
            Metric::FrameAgeAtSend => "frame_age_at_send",
        }
    }

    const fn index(self) -> usize {
        match self {
            Metric::VisualReaction => 0,
            Metric::ModelDecision => 1,
            Metric::ProposalToDispatch => 2,
            Metric::Audit => 3,
            Metric::PermitToL2 => 4,
            Metric::FrameAgeAtSend => 5,
        }
    }
}

/// P50, P95 and P99 with the sample count. Never a single average.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Default)]
pub struct LatencySummary {
    pub samples: u64,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub p99_ms: f64,
}

/// Bounded sample set with reservoir sampling.
///
/// Up to [`LatencyHistogram::CAP`] samples are kept exactly; beyond that a
/// pseudo-random subset is kept, so memory stays bounded and the percentiles
/// stay representative. Percentiles are computed by sorting on demand: exact,
/// and cheap at the sample counts a desktop session produces.
struct LatencyHistogram {
    samples: Mutex<SampleSet>,
}

struct SampleSet {
    values: Vec<u64>,
    seen: u64,
    rng: u64,
}

impl LatencyHistogram {
    const CAP: usize = 8_192;

    fn new() -> Self {
        Self {
            samples: Mutex::new(SampleSet {
                values: Vec::new(),
                seen: 0,
                rng: 0x9E37_79B9_7F4A_7C15,
            }),
        }
    }

    fn record(&self, value: Duration) {
        let ns = u64::try_from(value.as_nanos()).unwrap_or(u64::MAX);
        let mut set = self.samples.lock();
        set.seen += 1;
        if set.values.len() < Self::CAP {
            set.values.push(ns);
            return;
        }
        // reservoir sampling: keep the new sample with probability CAP / seen
        set.rng ^= set.rng << 13;
        set.rng ^= set.rng >> 7;
        set.rng ^= set.rng << 17;
        // A lossy histogram is lossy on purpose: these are bucket picks, not money.
        #[allow(clippy::cast_possible_truncation)]
        let index = (set.rng % set.seen) as usize;
        if index < Self::CAP {
            set.values[index] = ns;
        }
    }

    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss
    )]
    fn summary(&self) -> LatencySummary {
        let mut set = self.samples.lock();
        set.values.sort_unstable();
        let at = |quantile: f64| -> f64 {
            if set.values.is_empty() {
                return 0.0;
            }
            let rank = ((quantile / 100.0) * (set.values.len() as f64 - 1.0)).round() as usize;
            set.values[rank.min(set.values.len() - 1)] as f64 / 1_000_000.0
        };
        LatencySummary {
            samples: set.seen,
            p50_ms: at(50.0),
            p95_ms: at(95.0),
            p99_ms: at(99.0),
        }
    }
}

/// Counters that are cheap to keep and expensive to lose.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Default)]
pub struct Counters {
    pub frames_dropped: u64,
    pub keyframes_dropped: u64,
    pub audio_gaps: u64,
    pub proposals_rejected: u64,
    pub permits_refused: u64,
    /// Ordinary frames not sent because they were too old (design §5.6).
    pub frames_stale: u64,
    /// Keyframes sent late, and flagged for it.
    pub keyframes_delayed: u64,
    /// Ordinary frames not sent because the model's frame rate was already spent.
    pub frames_skipped: u64,
    pub queue_high_water: u32,
}

/// One counter of [`Counters`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Counter {
    FramesDropped,
    KeyframesDropped,
    AudioGaps,
    ProposalsRejected,
    PermitsRefused,
    FramesStale,
    KeyframesDelayed,
    FramesSkipped,
}

impl Counter {
    const fn index(self) -> usize {
        match self {
            Counter::FramesDropped => 0,
            Counter::KeyframesDropped => 1,
            Counter::AudioGaps => 2,
            Counter::ProposalsRejected => 3,
            Counter::PermitsRefused => 4,
            Counter::FramesStale => 5,
            Counter::KeyframesDelayed => 6,
            Counter::FramesSkipped => 7,
        }
    }
}

/// In-memory telemetry for one session. Shared between the components that
/// report into it; nothing here ever decides anything.
pub struct Telemetry {
    histograms: [LatencyHistogram; 6],
    counters: [AtomicU64; 8],
    queue_high_water: AtomicU32,
}

impl Default for Telemetry {
    fn default() -> Self {
        Self::new()
    }
}

impl Telemetry {
    pub fn new() -> Self {
        Self {
            histograms: std::array::from_fn(|_| LatencyHistogram::new()),
            counters: std::array::from_fn(|_| AtomicU64::new(0)),
            queue_high_water: AtomicU32::new(0),
        }
    }

    pub fn bump(&self, counter: Counter) {
        self.counters[counter.index()].fetch_add(1, Ordering::Relaxed);
    }

    /// Remembers the deepest a queue has been.
    pub fn note_queue_depth(&self, depth: usize) {
        self.queue_high_water
            .fetch_max(u32::try_from(depth).unwrap_or(u32::MAX), Ordering::Relaxed);
    }

    pub fn counters(&self) -> Counters {
        let get = |index: usize| self.counters[index].load(Ordering::Relaxed);
        Counters {
            frames_dropped: get(0),
            keyframes_dropped: get(1),
            audio_gaps: get(2),
            proposals_rejected: get(3),
            permits_refused: get(4),
            frames_stale: get(5),
            keyframes_delayed: get(6),
            frames_skipped: get(7),
            queue_high_water: self.queue_high_water.load(Ordering::Relaxed),
        }
    }

    pub fn record(&self, metric: Metric, value: Duration) {
        self.histograms[metric.index()].record(value);
    }

    /// Records the difference of two monotonic readings, saturating at zero.
    pub fn record_ns(&self, metric: Metric, from_mono_ns: u64, to_mono_ns: u64) {
        self.record(
            metric,
            Duration::from_nanos(to_mono_ns.saturating_sub(from_mono_ns)),
        );
    }

    pub fn summary(&self, metric: Metric) -> LatencySummary {
        self.histograms[metric.index()].summary()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentiles_separate_the_tail_from_the_median() {
        let telemetry = Telemetry::new();
        for i in 1..=100u64 {
            let ms = if i <= 95 { 10 } else { 500 };
            telemetry.record(Metric::Audit, Duration::from_millis(ms));
        }
        let summary = telemetry.summary(Metric::Audit);
        assert_eq!(summary.samples, 100);
        assert!((summary.p50_ms - 10.0).abs() < 0.2, "{summary:?}");
        assert!(summary.p95_ms < 20.0, "{summary:?}");
        assert!(summary.p99_ms > 400.0, "{summary:?}");
        assert_eq!(telemetry.summary(Metric::VisualReaction).samples, 0);
        telemetry.record_ns(Metric::PermitToL2, 10, 5);
        assert_eq!(telemetry.summary(Metric::PermitToL2).samples, 1);
    }
}
