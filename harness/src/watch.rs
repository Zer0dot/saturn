//! Why a `watch` ended, and whether that counts as success. A stop that
//! didn't reach its goal must fail, or an assertion over a partial tail passes.

/// Why the tail stopped.
#[derive(Debug)]
pub enum Stop {
    /// The canvas settled (`--until quiet`).
    Quiet,
    /// `-n` was reached.
    Count,
    /// The deadline passed.
    Timeout,
    /// The runtime closed the stream, so events were missed.
    StreamEnded { received: usize },
    /// The runtime dropped the queued events of this lagging stream.
    Lagged { received: usize },
    /// A frame arrived whose data was not JSON.
    Unparseable,
    /// Quiescence polling itself failed.
    Failed(anyhow::Error),
}

/// The loop's exit precedence, checked at the top of each iteration.
///
/// Goal before deadline: a batch that reaches `-n` as the deadline passes has
/// done what was asked, and reporting a timeout would contradict the events
/// already printed.
pub fn next_stop(shown: usize, max: Option<usize>, expired: bool) -> Option<Stop> {
    if max.is_some_and(|m| shown >= m) {
        return Some(Stop::Count);
    }
    if expired {
        return Some(Stop::Timeout);
    }
    None
}

/// What the caller asked for, which decides whether a stop is clean.
pub struct Goal {
    pub until_quiet: bool,
    /// `None` when `-n` was not given.
    pub max: Option<usize>,
    pub shown: usize,
    pub timeout_secs: u64,
}

/// `Ok(())` when the stop satisfied the request, else the reason it didn't.
pub fn verdict(stop: Stop, goal: &Goal) -> anyhow::Result<()> {
    match stop {
        Stop::Quiet | Stop::Count => Ok(()),
        Stop::Failed(e) => Err(e.context("polling the canvas for quiescence")),
        Stop::StreamEnded { received } => Err(anyhow::anyhow!(
            "the runtime closed the SSE stream after {received} event(s) — events were missed"
        )),
        Stop::Lagged { received } => Err(anyhow::anyhow!(
            "the runtime reset the lagging SSE stream after {received} event(s) — events were missed"
        )),
        Stop::Unparseable => Err(anyhow::anyhow!(
            "the runtime sent an event that is not JSON; the tail is incomplete"
        )),
        // A bare `watch --timeout N` is *asking* to end at the deadline.
        Stop::Timeout => match (goal.until_quiet, goal.max) {
            (true, _) => Err(anyhow::anyhow!(
                "timed out after {}s; the canvas never went quiet",
                goal.timeout_secs
            )),
            (false, Some(max)) => Err(anyhow::anyhow!(
                "timed out after {}s with {}/{max} event(s)",
                goal.timeout_secs,
                goal.shown
            )),
            (false, None) => Ok(()),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn goal(until_quiet: bool, max: Option<usize>, shown: usize) -> Goal {
        Goal {
            until_quiet,
            max,
            shown,
            timeout_secs: 30,
        }
    }

    /// The discriminating case: goal met AND deadline passed in the same
    /// iteration. Checking the deadline first reports a timeout while the
    /// requested events are already on stdout.
    #[test]
    fn a_met_goal_wins_over_a_passed_deadline() {
        assert!(matches!(next_stop(3, Some(3), true), Some(Stop::Count)));
        assert!(matches!(next_stop(2, Some(3), true), Some(Stop::Timeout)));
        assert!(matches!(next_stop(9, None, true), Some(Stop::Timeout)));
        assert!(next_stop(2, Some(3), false).is_none());
        assert!(next_stop(9, None, false).is_none());
    }

    #[test]
    fn reaching_the_goal_is_clean() {
        assert!(verdict(Stop::Quiet, &goal(true, None, 3)).is_ok());
        assert!(verdict(Stop::Count, &goal(false, Some(3), 3)).is_ok());
        // A met `-n` stays clean even when `--until quiet` was also asked for.
        assert!(verdict(Stop::Count, &goal(true, Some(3), 3)).is_ok());
    }

    /// A bare `watch --timeout N` asked to end at the deadline; anything with
    /// an unmet goal did not.
    #[test]
    fn a_deadline_is_clean_only_without_a_goal() {
        assert!(verdict(Stop::Timeout, &goal(false, None, 9)).is_ok());
        assert!(verdict(Stop::Timeout, &goal(true, None, 9)).is_err());
        assert!(verdict(Stop::Timeout, &goal(false, Some(5), 2)).is_err());
    }

    #[test]
    fn an_unmet_count_names_the_shortfall() {
        let err = verdict(Stop::Timeout, &goal(false, Some(5), 2)).unwrap_err();
        assert!(format!("{err}").contains("2/5"), "got {err}");
    }

    /// A truncated or lagged tail missed events — never a clean ending.
    #[test]
    fn a_truncated_stream_always_fails() {
        for g in [
            goal(false, None, 0),
            goal(true, None, 4),
            goal(false, Some(2), 2),
        ] {
            for stop in [
                Stop::StreamEnded { received: 4 },
                Stop::Lagged { received: 4 },
            ] {
                let err = verdict(stop, &g).unwrap_err();
                assert!(format!("{err}").contains("events were missed"), "got {err}");
            }
        }
    }

    #[test]
    fn an_unserializable_event_fails() {
        let err = verdict(Stop::Unparseable, &goal(false, None, 1)).unwrap_err();
        assert!(format!("{err}").contains("incomplete"), "got {err}");
    }

    /// A failed poll is not silence: a runtime that died mid-watch would
    /// otherwise end the tail as if the work had finished.
    #[test]
    fn a_failed_quiescence_poll_fails_and_keeps_its_cause() {
        let err = verdict(
            Stop::Failed(anyhow::anyhow!("GET /api/v1/agents → 500")),
            &goal(true, None, 2),
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("500"), "cause lost: {err:#}");
    }
}
