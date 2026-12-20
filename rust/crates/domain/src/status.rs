use jiff::Timestamp;

use crate::schedule::{ShowFacts, is_unreleased, waiting_for_release};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShowStatus {
    Paused,
    Completed,
    Working,
    Upcoming,
    Waiting,
    Testing,
}

/// Statuses known without loading the show's episode history.
pub fn fixed_status(paused: bool, completed: bool, working: bool) -> Option<ShowStatus> {
    if paused {
        Some(ShowStatus::Paused)
    } else if completed {
        Some(ShowStatus::Completed)
    } else if working {
        Some(ShowStatus::Working)
    } else {
        None
    }
}

/// The state a show is presented in, from the most to the least specific.
///
/// Working: a feed has proven it carries the show. Upcoming: not out yet. Waiting: it aired,
/// was hunted for a day, and is left to the routine feed read. Testing: everything else.
pub fn show_status(show: &ShowFacts, now: Timestamp) -> ShowStatus {
    if let Some(status) = fixed_status(show.paused, show.completed, show.working) {
        status
    } else if is_unreleased(show, now) {
        ShowStatus::Upcoming
    } else if waiting_for_release(show, now) {
        ShowStatus::Waiting
    } else {
        ShowStatus::Testing
    }
}
