//! The last few seconds of audio (design §5.3).
//!
//! Speech starts before anyone notices that it did. The ring keeps what was
//! just captured, so that when the model is asked to listen it can be given
//! the words that led up to that moment. It is a buffer, not a queue: nothing
//! ever waits on it, and it never grows past its capacity.

use skydive_protocol::AudioBlock;
use std::collections::VecDeque;
use std::time::Duration;

/// A bounded history of audio blocks, oldest first.
#[derive(Debug, Default)]
pub struct AudioRing {
    blocks: VecDeque<AudioBlock>,
    /// How much audio may be kept, in nanoseconds.
    capacity_ns: u64,
    kept_ns: u64,
}

impl AudioRing {
    /// A ring that keeps about `duration` of audio.
    pub fn with_capacity(duration: Duration) -> Self {
        Self {
            blocks: VecDeque::new(),
            capacity_ns: u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX),
            kept_ns: 0,
        }
    }

    /// How long a block sounds.
    fn duration_ns(block: &AudioBlock) -> u64 {
        if block.sample_rate == 0 {
            return 0;
        }
        u64::from(block.sample_count) * 1_000_000_000 / u64::from(block.sample_rate)
    }

    /// Adds a block and drops whatever no longer fits.
    ///
    /// Returns how many sequence numbers were skipped since the previous block:
    /// zero while the audio is continuous, and a hole in the recording otherwise.
    pub fn push(&mut self, block: AudioBlock) -> u64 {
        let skipped = self.blocks.back().map_or(0, |last| {
            block
                .audio_seq
                .0
                .saturating_sub(last.audio_seq.0.saturating_add(1))
        });
        self.kept_ns += Self::duration_ns(&block);
        self.blocks.push_back(block);
        while self.kept_ns > self.capacity_ns {
            let Some(dropped) = self.blocks.pop_front() else {
                break;
            };
            self.kept_ns = self.kept_ns.saturating_sub(Self::duration_ns(&dropped));
        }
        skipped
    }

    /// Everything captured at or after a moment, oldest first.
    pub fn since(&self, since_mono_ns: u64) -> impl Iterator<Item = &AudioBlock> {
        self.blocks
            .iter()
            .filter(move |block| block.captured_mono_ns >= since_mono_ns)
    }

    /// How much audio is held.
    pub fn span(&self) -> Duration {
        Duration::from_nanos(self.kept_ns)
    }

    pub fn len(&self) -> usize {
        self.blocks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use skydive_protocol::{AudioSeq, AudioSource, SessionId};

    /// 20 ms of 16 kHz mono.
    fn block(seq: u64, at_ms: u64) -> AudioBlock {
        AudioBlock {
            session_id: SessionId::new(),
            audio_seq: AudioSeq(seq),
            captured_mono_ns: at_ms * 1_000_000,
            sample_rate: 16_000,
            channels: 1,
            sample_count: 320,
            source: AudioSource::Microphone,
            payload: Bytes::from_static(&[0; 640]),
        }
    }

    #[test]
    fn the_ring_keeps_only_what_fits_and_drops_the_oldest_first() {
        let mut ring = AudioRing::with_capacity(Duration::from_millis(200));
        for seq in 0..50 {
            assert_eq!(
                ring.push(block(seq, seq * 20)),
                0,
                "the audio is continuous"
            );
        }
        assert!(
            ring.span() <= Duration::from_millis(200),
            "{}",
            ring.span().as_millis()
        );
        assert_eq!(ring.len(), 10, "ten blocks of twenty milliseconds");
        let first = ring.since(0).next().unwrap();
        assert_eq!(
            first.audio_seq,
            AudioSeq(40),
            "the forty oldest blocks are gone"
        );
    }

    #[test]
    fn a_hole_in_the_sequence_is_reported_and_not_papered_over() {
        let mut ring = AudioRing::with_capacity(Duration::from_secs(5));
        assert_eq!(
            ring.push(block(7, 0)),
            0,
            "the first block has nothing before it"
        );
        assert_eq!(ring.push(block(8, 20)), 0);
        assert_eq!(ring.push(block(12, 100)), 3, "three blocks never arrived");
        assert_eq!(ring.push(block(9, 40)), 0, "a late block is not a hole");
        let order: Vec<u64> = ring.since(0).map(|block| block.audio_seq.0).collect();
        assert_eq!(
            order,
            vec![7, 8, 12, 9],
            "blocks are kept in the order they arrived; a late one is not moved back"
        );
    }

    #[test]
    fn what_is_read_back_starts_where_asked() {
        let mut ring = AudioRing::with_capacity(Duration::from_secs(5));
        for seq in 0..10 {
            ring.push(block(seq, seq * 20));
        }
        let heard: Vec<u64> = ring
            .since(100_000_000)
            .map(|block| block.audio_seq.0)
            .collect();
        assert_eq!(heard, vec![5, 6, 7, 8, 9]);
        assert!(ring.since(u64::MAX).next().is_none());
    }
}
