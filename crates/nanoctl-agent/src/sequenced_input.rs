use std::collections::BTreeMap;
use std::sync::{
    Arc,
    atomic::{AtomicU32, Ordering},
};

const MAX_PENDING: usize = 64;

/// Sequence admission is independent of OS input injection.
#[derive(Default)]
pub(crate) struct SequencedInputState {
    pub(crate) next: u32,
    pub(crate) next_shared: Arc<AtomicU32>,
    pub(crate) pending: BTreeMap<u32, Vec<u8>>,
}

impl SequencedInputState {
    /// Check every event that dispatch would release while holding the same
    /// controller lock. A bounded key can also release buffered text.
    pub(crate) fn ready_batch_all(
        &self,
        sequence: u32,
        payload: &[u8],
        mut predicate: impl FnMut(&[u8]) -> bool,
    ) -> bool {
        if sequence != self.next {
            return true;
        }
        if !predicate(payload) {
            return false;
        }
        if self.pending.is_empty() {
            return true;
        }
        let mut next = sequence.wrapping_add(1);
        while let Some(payload) = self.pending.get(&next) {
            if !predicate(payload) {
                return false;
            }
            next = next.wrapping_add(1);
        }
        true
    }

    /// Returns `true` when `sequence` is the exact next expected event so the
    /// caller can dispatch `payload` directly without cloning it onto the heap.
    /// Out-of-order future events are buffered in `pending`; duplicates are ignored.
    pub(crate) fn admit_in_order(&mut self, sequence: u32, payload: &[u8]) -> bool {
        if sequence < self.next {
            return false;
        }
        if sequence > self.next {
            if self.pending.len() < MAX_PENDING {
                self.pending
                    .entry(sequence)
                    .or_insert_with(|| payload.to_vec());
            }
            return false;
        }
        true
    }

    #[cfg(test)]
    pub(crate) fn admit(&mut self, sequence: u32, payload: &[u8]) -> Option<Vec<u8>> {
        self.admit_in_order(sequence, payload)
            .then(|| payload.to_vec())
    }

    pub(crate) fn complete(&mut self) {
        self.next = self.next.wrapping_add(1);
        self.next_shared.store(self.next, Ordering::Release);
    }

    pub(crate) fn take_ready(&mut self) -> Option<Vec<u8>> {
        if self.pending.is_empty() {
            return None;
        }
        self.pending.remove(&self.next)
    }

    /// A reliable release marker occupies this sequence number. Input after
    /// resume cannot pass it, even when UDP overtakes the resumed WebSocket.
    pub(crate) fn recover(&mut self, sequence: u32) -> bool {
        if sequence < self.next {
            return false;
        }
        if !self.pending.is_empty() {
            self.pending.retain(|&pending, _| pending > sequence);
        }
        self.next = sequence;
        self.next_shared.store(self.next, Ordering::Release);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apply(
        state: &mut SequencedInputState,
        sequence: u32,
        payload: &[u8],
        applied: &mut Vec<Vec<u8>>,
    ) {
        let mut ready = state.admit(sequence, payload);
        while let Some(payload) = ready {
            applied.push(payload);
            state.complete();
            ready = state.take_ready();
        }
    }

    #[test]
    fn recovery_skips_lost_input_releases_and_rejects_late_pre_resume_keys() {
        let mut state = SequencedInputState::default();
        let mut applied = Vec::new();
        // Sequence zero was lost on both transports. A pre-resume key-up
        // and a post-resume key-down both arrive before the release marker.
        apply(&mut state, 1, &[5, 5, 7], &mut applied);
        apply(&mut state, 3, &[5, 4, 7], &mut applied);
        assert!(applied.is_empty());
        assert!(state.recover(2));
        assert_eq!(state.next_shared.load(Ordering::Acquire), 2);
        apply(&mut state, 2, &[7], &mut applied);
        assert_eq!(applied, [vec![7], vec![5, 4, 7]]);
        assert_eq!(state.next_shared.load(Ordering::Acquire), 4);
        apply(&mut state, 0, &[5, 4, 7], &mut applied);
        apply(&mut state, 1, &[5, 5, 7], &mut applied);
        assert!(!state.recover(2));
        assert_eq!(applied, [vec![7], vec![5, 4, 7]]);
        apply(&mut state, 4, &[5, 5, 7], &mut applied);
        assert_eq!(applied.last(), Some(&vec![5, 5, 7]));
    }

    #[test]
    fn gap_filling_key_with_buffered_text_requires_worker_for_entire_ready_batch() {
        let mut state = SequencedInputState::default();
        let text = [6, 2, 0, b'h', b'i'];
        let key = [5, 4, 3];
        let bounded = |payload: &[u8]| matches!(payload.first(), Some(3 | 5 | 7 | 13));
        assert!(state.admit(1, &text).is_none());
        assert!(state.admit(2, &key).is_none());
        assert!(!state.ready_batch_all(0, &key, bounded));
        // Planning must leave the entire batch for the ordered worker.
        assert_eq!(state.next, 0);
        assert_eq!(state.pending.len(), 2);
        let mut applied = Vec::new();
        apply(&mut state, 0, &key, &mut applied);
        assert_eq!(applied, [key.to_vec(), text.to_vec(), key.to_vec()]);
        assert_eq!(state.next_shared.load(Ordering::Acquire), 3);
        assert!(state.pending.is_empty());
        assert!(state.ready_batch_all(3, &key, bounded));
    }

    #[test]
    fn bounded_batch_stays_inline_and_text_beyond_a_hole_does_not_block_it() {
        let mut state = SequencedInputState::default();
        let key = [5, 4, 3];
        let bounded = |payload: &[u8]| matches!(payload.first(), Some(3 | 5 | 7 | 13));
        state.admit(1, &key);
        state.admit(3, &[6, 0, 0]);
        assert!(state.ready_batch_all(0, &key, bounded));
        let mut applied = Vec::new();
        apply(&mut state, 0, &key, &mut applied);
        assert_eq!(applied, [key.to_vec(), key.to_vec()]);
        assert!(!state.ready_batch_all(2, &key, bounded));
    }
}
