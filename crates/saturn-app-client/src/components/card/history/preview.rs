//! The card's typewriter owns prose. Only a new SSE assistant fence whose
//! row is present can retire it early; sync alone never closes a response.
#[derive(Default)]
pub(super) struct Preview {
    baseline: Option<i64>,
    ended: bool,
    serial: u64,
}

#[derive(Debug, PartialEq)]
pub(super) enum Transition {
    Hold,
    Retire,
    Schedule(u64),
}

impl Preview {
    pub(super) fn observe(&mut self, live: bool, fence: i64, present: bool) -> Transition {
        if live {
            if self.ended || self.baseline.is_none() {
                self.baseline = Some(fence);
                self.ended = false;
                self.serial += 1;
            }
        } else if let Some(baseline) = self.baseline {
            if fence > baseline && present {
                self.baseline = None;
                self.ended = false;
                return Transition::Retire;
            }
            if !self.ended {
                self.ended = true;
                return Transition::Schedule(self.serial);
            }
        }
        Transition::Hold
    }

    pub(super) fn expire(&mut self, serial: u64) -> bool {
        if self.ended && self.serial == serial {
            self.ended = false;
            self.baseline = None;
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Preview, Transition::*};

    #[test]
    fn repaired_rows_leave_live_and_unmatched_ended_typewriter_alone_until_expiry() {
        let mut state = Preview::default();
        assert_eq!(state.observe(true, 5, false), Hold);
        assert_eq!(state.observe(true, 5, true), Hold);
        let Schedule(timer) = state.observe(false, 5, true) else {
            panic!()
        };
        assert_eq!(state.observe(false, 5, true), Hold);
        assert!(state.expire(timer));
        assert!(!state.expire(timer));
        assert_eq!(state.observe(false, 7, true), Hold);
    }

    #[test]
    fn new_stream_or_canonical_takeover_cancels_older_retry() {
        let mut state = Preview::default();
        state.observe(true, 5, true);
        let Schedule(old) = state.observe(false, 5, false) else {
            panic!()
        };
        state.observe(true, 6, true);
        assert!(!state.expire(old));
        assert_eq!(state.observe(true, 7, true), Hold);
        let Schedule(next) = state.observe(false, 7, false) else {
            panic!()
        };
        assert_eq!(state.observe(false, 7, true), Retire);
        assert!(!state.expire(next));
    }
}
