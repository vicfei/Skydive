//! The media pipeline: what the model is shown, and what is dropped on the way (design §5).
//!
//! Frames arrive continuously and models are slow. Nothing in here may block
//! the core, and nothing may grow without a bound, so frames are handed over
//! through a [`Mailbox`]: a few ordinary frames, newest first, and one keyframe
//! that no ordinary frame can displace. The [`audio::AudioRing`] keeps the last
//! few seconds of sound for the moment someone starts listening.

pub mod audio;
pub mod scheduler;

use parking_lot::Mutex;
use skydive_telemetry::{Counter, Telemetry};
use std::collections::VecDeque;
use std::sync::Arc;
use tokio::sync::Notify;

struct State<T> {
    /// Ordinary frames waiting to be taken, oldest first.
    ordinary: VecDeque<T>,
    /// The keyframe waiting to be taken, if any.
    keyframe: Option<T>,
    senders: usize,
}

/// A bounded handover to a slow consumer.
struct Mailbox<T> {
    state: Mutex<State<T>>,
    ready: Notify,
    /// How many ordinary frames may wait at once.
    capacity: usize,
    counters: Arc<Telemetry>,
}

/// The producing side. Cloning it is cheap; the consumer sees the end once every clone is gone.
pub struct MailboxSender<T>(Arc<Mailbox<T>>);

/// The consuming side.
pub struct MailboxReceiver<T>(Arc<Mailbox<T>>);

/// Creates a handover that holds at most `capacity` ordinary frames and one keyframe.
pub fn mailbox<T>(
    capacity: usize,
    counters: Arc<Telemetry>,
) -> (MailboxSender<T>, MailboxReceiver<T>) {
    let shared = Arc::new(Mailbox {
        state: Mutex::new(State {
            ordinary: VecDeque::new(),
            keyframe: None,
            senders: 1,
        }),
        ready: Notify::new(),
        capacity,
        counters,
    });
    (MailboxSender(Arc::clone(&shared)), MailboxReceiver(shared))
}

impl<T> Clone for MailboxSender<T> {
    fn clone(&self) -> Self {
        self.0.state.lock().senders += 1;
        Self(Arc::clone(&self.0))
    }
}

impl<T> Drop for MailboxSender<T> {
    fn drop(&mut self) {
        let last = {
            let mut state = self.0.state.lock();
            state.senders -= 1;
            state.senders == 0
        };
        if last {
            // a consumer waiting for a frame has to learn that none will come
            self.0.ready.notify_one();
        }
    }
}

impl<T> MailboxSender<T> {
    /// Hands over one item without ever waiting. What does not fit is dropped and counted.
    pub fn offer(&self, item: T, keyframe: bool) {
        let mut state = self.0.state.lock();
        let counters = &self.0.counters;
        if keyframe {
            // A keyframe shows the screen as it is now. Anything older that is still
            // waiting describes a screen that no longer exists.
            while state.ordinary.pop_front().is_some() {
                counters.bump(Counter::FramesDropped);
            }
            if state.keyframe.replace(item).is_some() {
                counters.bump(Counter::KeyframesDropped);
            }
        } else {
            while state.ordinary.len() >= self.0.capacity {
                let _ = state.ordinary.pop_front();
                counters.bump(Counter::FramesDropped);
            }
            state.ordinary.push_back(item);
        }
        drop(state);
        self.0.ready.notify_one();
    }
}

impl<T> MailboxReceiver<T> {
    /// Waits for the next item. Returns `None` once every sender is gone and nothing is left.
    pub async fn recv(&self) -> Option<T> {
        loop {
            if let Some(item) = self.take() {
                return Some(item);
            }
            if self.0.state.lock().senders == 0 {
                return None;
            }
            // `notify_one` leaves a permit when nobody is waiting, so a frame offered
            // between the check above and this wait is not missed.
            self.0.ready.notified().await;
        }
    }

    /// The next item, if one is waiting.
    pub fn try_recv(&self) -> Option<T> {
        self.take()
    }

    /// How many items are waiting: at most the capacity plus one keyframe.
    pub fn len(&self) -> usize {
        let state = self.0.state.lock();
        state.ordinary.len() + usize::from(state.keyframe.is_some())
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn take(&self) -> Option<T> {
        let mut state = self.0.state.lock();
        state.keyframe.take().or_else(|| state.ordinary.pop_front())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mailbox_of(capacity: usize) -> (MailboxSender<u32>, MailboxReceiver<u32>, Arc<Telemetry>) {
        let counters = Arc::new(Telemetry::new());
        let (sender, receiver) = mailbox(capacity, Arc::clone(&counters));
        (sender, receiver, counters)
    }

    #[tokio::test]
    async fn a_slow_consumer_keeps_the_newest_frames_and_loses_the_older_ones() {
        let (sender, receiver, counters) = mailbox_of(2);
        for frame in 1..=5 {
            sender.offer(frame, false);
            assert!(receiver.len() <= 2, "never more than the capacity");
        }
        assert_eq!(counters.counters().frames_dropped, 3);

        // a keyframe clears what is older than it and is taken first
        sender.offer(100, true);
        assert_eq!(receiver.len(), 1);
        assert_eq!(counters.counters().frames_dropped, 5);
        sender.offer(6, false);
        sender.offer(7, false);
        assert_eq!(receiver.recv().await, Some(100));
        assert_eq!(receiver.recv().await, Some(6));
        assert_eq!(receiver.recv().await, Some(7));

        // a keyframe nobody took in time is replaced by a newer one, and that is counted apart
        sender.offer(200, true);
        sender.offer(201, true);
        assert_eq!(counters.counters().keyframes_dropped, 1);
        assert_eq!(receiver.recv().await, Some(201));
    }

    #[tokio::test]
    async fn the_consumer_sees_the_end_only_after_every_sender_is_gone() {
        let (sender, receiver, _) = mailbox_of(1);
        let clone = sender.clone();
        drop(sender);
        clone.offer(1, false);
        drop(clone);
        assert_eq!(
            receiver.try_recv(),
            Some(1),
            "what was offered before the end is still delivered"
        );
        assert_eq!(
            receiver.recv().await,
            None,
            "and then the consumer learns that there is no more"
        );
    }

    #[tokio::test]
    async fn a_frame_offered_while_the_consumer_waits_is_not_missed() {
        let (sender, receiver, _) = mailbox_of(1);
        let waiter = tokio::spawn(async move { receiver.recv().await });
        tokio::task::yield_now().await;
        sender.offer(42, false);
        assert_eq!(waiter.await.unwrap(), Some(42));
    }
}
