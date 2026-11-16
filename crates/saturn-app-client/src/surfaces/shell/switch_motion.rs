//! Pure timing for the agent-switch glass: cover, swap at full cover, reveal.

pub const COVER_MS: f64 = 140.;
pub const REVEAL_MS: f64 = 280.;

/// Cover easing, `1-(1-p)²`.
pub fn ease_out_quad(p: f64) -> f64 {
    1. - (1. - p).powi(2)
}

/// The production branch easing, `cubic-bezier(.2,.75,.2,1)`.
pub fn branch_ease(p: f64) -> f64 {
    cubic_bezier(0.2, 0.75, 0.2, 1., p)
}

fn cubic_bezier(x1: f64, y1: f64, x2: f64, y2: f64, t: f64) -> f64 {
    let t = t.clamp(0., 1.);
    let curve = |a: f64, b: f64, u: f64| {
        3. * (1. - u).powi(2) * u * a + 3. * (1. - u) * u * u * b + u.powi(3)
    };
    let (mut lo, mut hi, mut u) = (0., 1., t);
    for _ in 0..30 {
        u = (lo + hi) / 2.;
        if curve(x1, x2, u) < t {
            lo = u;
        } else {
            hi = u;
        }
    }
    curve(y1, y2, u)
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Tween {
    Cover,
    Reveal,
}

/// One pane. `P` is the pending selection applied at full cover; the last
/// request wins and the pane rises from its current level, never jumping.
#[derive(Clone, Debug, PartialEq)]
pub struct GlassMotion<P> {
    level: f64,
    from: f64,
    start: f64,
    duration: f64,
    tween: Option<Tween>,
    pending: Option<P>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct GlassFrame<P> {
    pub level: f64,
    /// Present exactly once per cover, on the frame the pane is fully opaque.
    pub swap: Option<P>,
    pub active: bool,
}

impl<P> Default for GlassMotion<P> {
    fn default() -> Self {
        Self {
            level: 0.,
            from: 0.,
            start: 0.,
            duration: 0.,
            tween: None,
            pending: None,
        }
    }
}

impl<P: Clone> GlassMotion<P> {
    #[cfg(test)]
    fn level(&self) -> f64 {
        self.level
    }
    pub fn active(&self) -> bool {
        self.tween.is_some()
    }

    /// Start (or retarget) a cover towards `pending` from the level at `now`.
    pub fn begin(&mut self, now: f64, pending: P) {
        self.advance(now);
        self.pending = Some(pending);
        self.from = self.level;
        self.start = now;
        self.duration = COVER_MS * (1. - self.level);
        self.tween = Some(Tween::Cover);
    }

    /// Start already fully covered: the swap lands on the next frame and only
    /// the reveal runs. Used when the content jumps in the same frame (a pick
    /// that closes the compact rail overlay), so no partial cover can show it.
    pub fn begin_covered(&mut self, now: f64, pending: P) {
        self.pending = Some(pending);
        self.level = 1.;
        self.from = 1.;
        self.start = now;
        self.duration = 0.;
        self.tween = Some(Tween::Cover);
    }

    pub fn advance(&mut self, now: f64) -> GlassFrame<P> {
        let mut swap = None;
        if let Some(tween) = self.tween {
            let p = if self.duration > 0. {
                ((now - self.start) / self.duration).clamp(0., 1.)
            } else {
                1.
            };
            match tween {
                Tween::Cover if p >= 1. => {
                    self.level = 1.;
                    swap = self.pending.take();
                    self.from = 1.;
                    self.start = now;
                    self.duration = REVEAL_MS;
                    self.tween = Some(Tween::Reveal);
                }
                Tween::Cover => self.level = self.from + (1. - self.from) * ease_out_quad(p),
                Tween::Reveal if p >= 1. => {
                    self.level = 0.;
                    self.tween = None;
                }
                Tween::Reveal => self.level = self.from * (1. - branch_ease(p)),
            }
        }
        GlassFrame {
            level: self.level,
            swap,
            active: self.active(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(motion: &mut GlassMotion<&'static str>, until: f64) -> Vec<(f64, &'static str)> {
        let mut swaps = Vec::new();
        let mut t = motion.start;
        while t <= until {
            if let Some(s) = motion.advance(t).swap {
                swaps.push((t, s));
            }
            t += 1.;
        }
        swaps
    }

    #[test]
    fn switch_covers_in_140ms_swaps_once_at_full_cover_and_clears_by_420ms() {
        let mut m = GlassMotion::default();
        m.begin(1000., "lyra");
        assert_eq!(m.advance(1000.).level, 0.);
        let mid = m.advance(1070.);
        assert!(
            mid.swap.is_none() && mid.level > 0.7 && mid.level < 0.8,
            "{mid:?}"
        );
        assert!(m.advance(1139.).swap.is_none());
        let full = m.advance(1140.);
        assert_eq!((full.level, full.swap), (1., Some("lyra")));
        assert!(m.advance(1141.).swap.is_none(), "one swap per cover");
        let revealing = m.advance(1280.);
        assert!(revealing.level > 0. && revealing.level < 0.2 && revealing.active);
        let done = m.advance(1420.);
        assert_eq!((done.level, done.active), (0., false));
    }

    #[test]
    fn rapid_switches_keep_one_pane_and_last_target_wins() {
        let mut m = GlassMotion::default();
        m.begin(0., "lyra");
        m.advance(40.);
        m.begin(40., "scout");
        m.advance(60.);
        m.begin(60., "reviewer");
        let swaps = run(&mut m, 600.);
        assert!(
            matches!(swaps[..], [(t, "reviewer")] if t > 60. && t <= 60. + COVER_MS),
            "{swaps:?}"
        );
        assert!(!m.active());
    }

    #[test]
    fn retarget_during_reveal_rises_from_current_level_without_jump() {
        let mut m = GlassMotion::default();
        m.begin(0., "dave");
        assert_eq!(run(&mut m, 250.), vec![(140., "dave")]);
        let before = m.level();
        assert!(before > 0. && before < 1.);
        m.begin(250., "atlas");
        let after = m.advance(250.).level;
        assert!((after - before).abs() < 1e-9, "{before} → {after}");
        let mut last = after;
        for t in 251..400 {
            let frame = m.advance(t as f64);
            if frame.swap == Some("atlas") {
                assert!(frame.level == 1. && (t as f64) <= 250. + COVER_MS);
                return;
            }
            assert!(frame.level >= last, "monotonic cover");
            last = frame.level;
        }
        panic!("never swapped to atlas");
    }

    #[test]
    fn covered_start_is_opaque_immediately_swaps_next_frame_then_only_reveals() {
        let mut m = GlassMotion::default();
        m.begin_covered(500., "lyra");
        assert_eq!(m.level(), 1., "full cover before any frame runs");
        assert!(m.active());
        let first = m.advance(516.);
        assert_eq!((first.level, first.swap), (1., Some("lyra")));
        let mut last = 1.;
        for t in 517..1000 {
            let frame = m.advance(t as f64);
            assert!(frame.swap.is_none() && frame.level <= last, "reveal only");
            last = frame.level;
        }
        assert_eq!((last, m.active()), (0., false));
        assert_eq!(m.advance(516. + REVEAL_MS).level, 0.);
    }

    #[test]
    fn easings_match_spec_curves() {
        assert_eq!(ease_out_quad(0.5), 0.75);
        assert!(branch_ease(0.).abs() < 1e-6 && (branch_ease(1.) - 1.).abs() < 1e-6);
        // cubic-bezier(.2,.75,.2,1) is front-loaded: well past half by p=.3.
        assert!(
            branch_ease(0.3) > 0.7 && branch_ease(0.3) < 0.85,
            "{}",
            branch_ease(0.3)
        );
    }
}
