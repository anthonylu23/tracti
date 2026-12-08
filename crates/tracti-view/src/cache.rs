//! What each panel's data was loaded for, so a client asks again only
//! when it is stale: after new data lands (a scan, a pull, a meter poll)
//! or when the question changed (another range, grouping or filter).
//! Switching views then shows what was preloaded, with no request.

use crate::worker::Slot;
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// How long figures that move with the clock (pace, "2h ago", a window's
/// reset) may go without a reload when no new rows land.
pub const MAX_AGE: Duration = Duration::from_secs(300);

#[derive(Debug, Default)]
pub struct Freshness {
    /// Bumped whenever the data behind every panel may have changed.
    epoch: u64,
    last_bump: Option<Instant>,
    /// slot → (epoch, the query's key) of the last job sent.
    loaded: HashMap<Slot, (u64, String)>,
}

impl Freshness {
    /// New data landed: every panel is stale.
    pub fn bump(&mut self) {
        self.epoch += 1;
        self.last_bump = Some(Instant::now());
    }

    /// After a sync (a rescan) that stored `rows`: everything is stale
    /// when rows landed, on the first sync, or when the last bump is older
    /// than `max_age`. True when it bumped (the client reloads).
    pub fn after_sync(&mut self, rows: u64, max_age: Duration) -> bool {
        let old = self.last_bump.is_none_or(|t| t.elapsed() >= max_age);
        if rows > 0 || old {
            self.bump();
            true
        } else {
            false
        }
    }

    /// Whether `slot` holds (or is loading) the answer to `key` since the
    /// last bump.
    pub fn is_fresh(&self, slot: Slot, key: &str) -> bool {
        self.loaded
            .get(&slot)
            .is_some_and(|(e, k)| *e == self.epoch && k == key)
    }

    /// A job for `slot` was sent, answering `key`.
    pub fn mark(&mut self, slot: Slot, key: impl Into<String>) {
        self.loaded.insert(slot, (self.epoch, key.into()));
    }

    /// A job failed: ask again next time.
    pub fn forget(&mut self, slot: Slot) {
        self.loaded.remove(&slot);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_after_a_bump_or_another_key() {
        let mut f = Freshness::default();
        assert!(!f.is_fresh(Slot::Tree, "7d"));
        f.mark(Slot::Tree, "7d");
        assert!(f.is_fresh(Slot::Tree, "7d"));
        assert!(!f.is_fresh(Slot::Tree, "30d"));
        f.bump();
        assert!(!f.is_fresh(Slot::Tree, "7d"));
        f.mark(Slot::Tree, "7d");
        f.forget(Slot::Tree);
        assert!(!f.is_fresh(Slot::Tree, "7d"));
    }

    #[test]
    fn a_sync_without_rows_keeps_data_until_it_ages() {
        let mut f = Freshness::default();
        assert!(f.after_sync(0, MAX_AGE), "the first sync always loads");
        f.mark(Slot::Tree, "7d");
        assert!(!f.after_sync(0, MAX_AGE));
        assert!(f.is_fresh(Slot::Tree, "7d"));
        assert!(f.after_sync(3, MAX_AGE), "new rows");
        f.mark(Slot::Tree, "7d");
        assert!(f.after_sync(0, Duration::ZERO), "aged out");
        assert!(!f.is_fresh(Slot::Tree, "7d"));
    }
}
