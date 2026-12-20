//! Watching works for updates on sites that send no notification.
//!
//! AO3 mails its subscribers when a work gets a chapter; other sites (Wattpad) do not, so
//! Fanfold looks at the page of each work it downloads from them now and then. A look is
//! cheap (one small request, no download): it reads the [`PageState`], and a download is
//! queued only when that differs from the state the last look saw.
//!
//! Pure: the caller supplies the time.

use std::time::Duration;

use crate::{Timestamp, timestamp};

/// What a look at a work's page tells about it: enough to see a new chapter, a chapter taken
/// down or the work being completed, without downloading anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PageState {
    /// Chapters (parts) published.
    pub chapters: u32,
    /// When the latest chapter was published, when the site says.
    pub last_published: Option<Timestamp>,
    /// Whether the site marks the work complete.
    pub complete: bool,
}

/// What Fanfold knows about a watched work's page: the state the last good look saw (kept
/// when a later look fails), and when it was last looked at.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Watch {
    pub seen: Option<PageState>,
    pub looked_at: Option<Timestamp>,
}

/// How often works are looked at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WatchSchedule {
    /// Works still being written.
    pub ongoing: Duration,
    /// Works marked complete (an epilogue still comes now and then).
    pub complete: Duration,
}

impl Default for WatchSchedule {
    fn default() -> Self {
        Self {
            ongoing: Duration::from_hours(6),
            complete: Duration::from_hours(7 * 24),
        }
    }
}

impl WatchSchedule {
    /// When `watch` is next due; `None` (now) for a work never looked at. A failed look counts
    /// as a look, so a site in trouble or a work taken down is not asked again at once.
    #[must_use]
    pub fn next_look(&self, watch: &Watch) -> Option<Timestamp> {
        let every = match watch.seen {
            Some(PageState { complete: true, .. }) => self.complete,
            _ => self.ongoing,
        };
        Some(timestamp::add(watch.looked_at?, every))
    }

    /// Whether `watch` is due at `now`.
    #[must_use]
    pub fn is_due(&self, watch: &Watch, now: Timestamp) -> bool {
        self.next_look(watch).is_none_or(|due| due <= now)
    }
}

/// Whether a page that now shows `now` changed since it showed `before`.
///
/// A change is worth a download. A page never seen before counts as changed: nothing says
/// the book has what it shows (and a download that finds no new chapter is cheap and quiet).
#[must_use]
pub fn changed(before: Option<&PageState>, now: &PageState) -> bool {
    before != Some(now)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(secs: i64) -> Timestamp {
        Timestamp::from_second(secs).unwrap()
    }

    const HOUR: i64 = 60 * 60;

    fn state(chapters: u32, complete: bool) -> PageState {
        PageState {
            chapters,
            last_published: Some(at(1_000)),
            complete,
        }
    }

    fn looked(seen: Option<PageState>, secs: i64) -> Watch {
        Watch {
            seen,
            looked_at: Some(at(secs)),
        }
    }

    #[test]
    fn a_work_never_looked_at_is_due_now() {
        let schedule = WatchSchedule::default();
        assert_eq!(schedule.next_look(&Watch::default()), None);
        assert!(schedule.is_due(&Watch::default(), at(0)));
        // Seen once, by a look whose time was lost: due as well.
        let seen = Watch {
            seen: Some(state(1, true)),
            looked_at: None,
        };
        assert!(schedule.is_due(&seen, at(0)));
    }

    #[test]
    fn ongoing_works_are_due_every_six_hours_and_complete_ones_weekly() {
        let schedule = WatchSchedule::default();
        let ongoing = looked(Some(state(3, false)), 0);
        assert!(!schedule.is_due(&ongoing, at(6 * HOUR - 1)));
        assert!(schedule.is_due(&ongoing, at(6 * HOUR)));

        let complete = looked(Some(state(3, true)), 0);
        assert!(!schedule.is_due(&complete, at(6 * HOUR)));
        assert!(!schedule.is_due(&complete, at(7 * 24 * HOUR - 1)));
        assert!(schedule.is_due(&complete, at(7 * 24 * HOUR)));
    }

    #[test]
    fn a_work_never_seen_waits_like_an_ongoing_one_after_a_failed_look() {
        let schedule = WatchSchedule::default();
        assert_eq!(schedule.next_look(&looked(None, 0)), Some(at(6 * HOUR)));
    }

    #[test]
    fn a_new_chapter_a_removed_one_or_completion_is_a_change() {
        let before = state(3, false);
        assert!(!changed(Some(&before), &before));
        assert!(changed(None, &before));
        assert!(changed(Some(&before), &state(4, false)));
        assert!(changed(Some(&before), &state(2, false)));
        assert!(changed(Some(&before), &state(3, true)));
        let republished = PageState {
            last_published: Some(at(2_000)),
            ..before
        };
        assert!(changed(Some(&before), &republished));
    }
}
