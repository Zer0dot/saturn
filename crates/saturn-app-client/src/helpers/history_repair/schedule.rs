use crate::models::HistorySyncError;

const BURST: u64 = 150;
const PERIOD: u64 = 30_000;
const QUIET: u64 = 2_000;

#[derive(Default, Debug)]
pub(super) struct Schedule {
    visible: bool,
    stopped: bool,
    tail: Option<u64>,
    older: Option<u64>,
    quiet: Option<u64>,
    receipts: Option<u64>,
    periodic: u64,
    failures: u32,
    retry_after: u64,
    pub flight: Option<Flight>,
    serial: u64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Flight {
    pub older: bool,
    serial: u64,
}

impl Schedule {
    pub fn reset(&mut self, now: u64, visible: bool) {
        *self = Self {
            serial: self.serial,
            visible,
            periodic: now + PERIOD,
            ..Self::default()
        };
        self.trigger(now);
    }

    pub fn visibility(&mut self, now: u64, visible: bool) {
        self.visible = visible;
        if visible {
            self.trigger(now);
        }
    }

    pub fn trigger(&mut self, now: u64) {
        self.tail.get_or_insert(now + BURST);
    }

    pub fn recovering(&self) -> bool {
        self.failures > 0
    }

    pub fn retry(&mut self, now: u64) {
        self.stopped = false;
        self.retry_after = 0;
        self.trigger(now);
    }

    pub fn older(&mut self, now: u64) {
        if !self.flight.is_some_and(|f| f.older) {
            self.older.get_or_insert(now);
        }
    }

    pub fn arrival(&mut self, now: u64, conflict: bool) {
        if conflict || self.quiet.is_some() {
            self.quiet = Some(now + QUIET);
        }
    }

    fn tail_due(&self) -> u64 {
        [self.tail, self.receipts, self.quiet]
            .into_iter()
            .flatten()
            .fold(self.periodic, u64::min)
    }

    pub fn deadline(&self) -> Option<u64> {
        (self.visible && !self.stopped && self.flight.is_none()).then(|| {
            self.tail_due()
                .min(self.older.unwrap_or(u64::MAX))
                .max(self.retry_after)
        })
    }

    pub fn dispatch(&mut self, now: u64) {
        if self.deadline().is_none_or(|at| now < at) {
            return;
        }
        self.serial += 1;
        let older = self.older.is_some_and(|at| at < self.tail_due());
        if older {
            self.older = None;
        } else {
            self.tail = None;
            self.quiet = None;
            if self.periodic <= now + BURST {
                self.periodic = now + PERIOD;
            }
            if self.receipts.is_some_and(|at| at <= now) {
                self.receipts = None;
            }
        }
        self.flight = Some(Flight {
            serial: self.serial,
            older,
        });
    }

    pub fn success(&mut self, now: u64, leftovers: bool, receipts: Option<u32>) {
        self.flight = None;
        self.failures = 0;
        self.retry_after = 0;
        if leftovers {
            self.arrival(now, true);
        }
        if let Some(delay) = receipts {
            let at = now + u64::from(delay);
            self.receipts = Some(at.min(self.receipts.unwrap_or(at)));
        }
    }

    pub fn failure(&mut self, now: u64, error: HistorySyncError, jitter: f64) {
        let flight = self.flight.take();
        if flight.is_some_and(|flight| flight.older) {
            self.older(now);
        } else {
            self.trigger(now);
        }
        if error != HistorySyncError::Transient {
            self.failures = 1;
            self.stopped = true;
            return;
        }
        let delay = (1000 << self.failures) as f64 * (0.9 + 0.2 * jitter);
        self.failures = (self.failures + 1).min(5);
        self.retry_after = now + (delay as u64).min(PERIOD);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn focus_during_pagination_queues_one_fresh_tail() {
        let mut s = Schedule::default();
        s.reset(0, true);
        s.older(1);
        s.dispatch(1);
        assert!(s.flight.unwrap().older);
        s.trigger(200);
        s.trigger(201);
        assert_eq!(s.deadline(), None);
        s.success(500, false, None);
        s.dispatch(500);
        assert!(!s.flight.unwrap().older);
        s.trigger(501);
        s.trigger(502);
        s.success(503, false, None);
        assert_eq!(s.deadline(), Some(651));
        s.dispatch(651);
        s.success(652, false, None);
        assert_eq!(s.deadline(), Some(PERIOD));
    }

    #[test]
    fn visible_tick_is_independent_of_row_traffic_and_hidden_views_sleep() {
        for traffic in [false, true] {
            let mut s = Schedule::default();
            s.reset(0, true);
            let mut checks = vec![];
            for now in 0..=60_000 {
                if traffic && now % 100 == 0 {
                    s.arrival(now, true);
                }
                s.dispatch(now);
                if s.flight.is_some() {
                    checks.push(now);
                    s.success(now, traffic, None);
                }
            }
            assert_eq!(checks, [150, 30_000, 60_000]);
            s.visibility(61_000, false);
            s.dispatch(100_000);
            assert_eq!(s.flight, None);
            assert_eq!(s.deadline(), None);
            s.visibility(101_000, true);
            s.dispatch(101_000);
            assert!(s.flight.is_some());
        }
    }

    #[test]
    fn rejected_page_stays_paused_until_manual_retry() {
        let mut s = Schedule::default();
        s.reset(0, true);
        s.older(1);
        s.dispatch(1);
        s.failure(10, HistorySyncError::Invalid, 0.5);
        s.trigger(100);
        assert_eq!(s.deadline(), None);
        s.retry(200);
        s.dispatch(200);
        assert!(s.flight.unwrap().older);
    }

    #[test]
    fn timeout_backoff_is_bounded_and_navigation_retires_serials() {
        let mut s = Schedule::default();
        s.reset(0, true);
        for delay in [1, 2, 4, 8, 16, 30, 30] {
            let now = s.deadline().unwrap();
            s.dispatch(now);
            s.failure(now, HistorySyncError::Transient, 0.5);
            assert_eq!(s.deadline(), Some(now + delay * 1000));
        }
        s.dispatch(120_000);
        let expired = s.flight.unwrap();
        s.reset(120_001, true);
        s.dispatch(121_000);
        assert_ne!(s.flight.unwrap(), expired);
        s.failure(122_000, HistorySyncError::Invalid, 0.5);
        s.trigger(122_001);
        assert_eq!(s.deadline(), None);
        s.retry(122_002);
        assert!(s.deadline().is_some());
    }
}
