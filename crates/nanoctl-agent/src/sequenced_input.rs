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
        self.pending.remove(&self.next)
    }

    /// A reliable release marker occupies this sequence number. Input after
    /// resume cannot pass it, even when UDP overtakes the resumed WebSocket.
    pub(crate) fn recover(&mut self, sequence: u32) -> bool {
        if sequence < self.next {
            return false;
        }
        self.pending.retain(|&pending, _| pending > sequence);
        self.next = sequence;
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
}
