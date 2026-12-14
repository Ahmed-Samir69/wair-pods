//! When the case of a connected pair opens, the popup shows its batteries once
//! (`CasePopupState.cs`): one opening, one presentation, 12 s at most.

use std::collections::HashMap;
use std::time::{Duration, Instant};

pub const LIFETIME: Duration = Duration::from_secs(12);
/// Matches the nearby logic's 45 s absence window, including adverts with both buds outside.
const FORGET: Duration = Duration::from_secs(45);

#[derive(Default)]
pub struct CasePopup {
    open: HashMap<u64, (bool, Instant)>,
    deadline: Option<Instant>,
    /// The pair shown.
    pub address: Option<u64>,
    /// Moves on every new opening, so the card plays its entrance again.
    pub presentation: u64,
}

impl CasePopup {
    /// A checked advert of a pair with a case.
    pub fn observe(&mut self, address: u64, lid_open: bool, bud_in_case: bool, now: Instant) {
        let was_open = self.open.get(&address).is_some_and(|&(open, seen)| open && now - seen < FORGET);
        // The lid flag is unreliable once both buds have left the case.
        self.open.insert(address, (if bud_in_case { lid_open } else { was_open }, now));
        if !bud_in_case {
            return;
        }
        if !lid_open {
            self.dismiss(address);
        } else if !was_open {
            self.address = Some(address);
            self.presentation += 1;
            self.deadline = Some(now + LIFETIME);
        }
    }

    pub fn dismiss(&mut self, address: u64) {
        if self.address == Some(address) {
            self.address = None;
        }
    }

    /// True when the shown pair's time ran out (it is then hidden).
    pub fn expire(&mut self, now: Instant) -> bool {
        if self.address.is_none() || self.deadline.is_some_and(|d| now < d) {
            return false;
        }
        self.address = None;
        true
    }

    /// When [`Self::expire`] next has something to do.
    pub fn next_deadline(&self) -> Option<Instant> { self.address.and(self.deadline) }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: u64 = 0xA;

    #[test]
    fn one_opening_one_presentation() {
        let t = Instant::now();
        let mut c = CasePopup::default();
        c.observe(A, false, true, t);
        assert_eq!(c.address, None);
        c.observe(A, true, true, t);
        assert_eq!((c.address, c.presentation), (Some(A), 1));
        // More adverts of the same opening change nothing.
        c.observe(A, true, true, t + Duration::from_secs(1));
        assert_eq!(c.presentation, 1);
        c.observe(A, false, true, t + Duration::from_secs(2));
        assert_eq!(c.address, None);
        c.observe(A, true, true, t + Duration::from_secs(3));
        assert_eq!((c.address, c.presentation), (Some(A), 2));
    }

    #[test]
    fn buds_out_of_the_case_keep_the_last_lid_state() {
        let t = Instant::now();
        let mut c = CasePopup::default();
        c.observe(A, true, true, t);
        // Both buds out: the lid flag says closed, but nothing changes.
        c.observe(A, false, false, t + Duration::from_secs(1));
        assert_eq!(c.address, Some(A));
        // Back in with the lid still open: no second presentation.
        c.observe(A, true, true, t + Duration::from_secs(2));
        assert_eq!(c.presentation, 1);
    }

    #[test]
    fn it_expires_after_12_seconds_and_dismissal_hides_it() {
        let t = Instant::now();
        let mut c = CasePopup::default();
        c.observe(A, true, true, t);
        assert!(!c.expire(t + Duration::from_secs(11)));
        assert!(c.expire(t + LIFETIME));
        assert_eq!(c.address, None);
        assert!(!c.expire(t + LIFETIME));

        c.observe(A, false, true, t + Duration::from_secs(13));
        c.observe(A, true, true, t + Duration::from_secs(14));
        c.dismiss(A);
        assert_eq!(c.address, None);
        assert_eq!(c.next_deadline(), None);
    }

    #[test]
    fn a_lid_seen_open_long_ago_counts_as_a_new_opening() {
        let t = Instant::now();
        let mut c = CasePopup::default();
        c.observe(A, true, true, t);
        c.dismiss(A);
        c.observe(A, true, true, t + FORGET);
        assert_eq!((c.address, c.presentation), (Some(A), 2));
    }
}
