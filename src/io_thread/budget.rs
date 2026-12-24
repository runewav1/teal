//! Bound input retained while a child or remote transport stops reading.
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

const LIMIT: usize = 16 * 1024 * 1024;

#[derive(Debug, Default)]
pub(super) struct Budget {
    used: Mutex<usize>,
    writable: Condvar,
}

pub(super) struct Reservation {
    budget: Arc<Budget>,
    bytes: usize,
}

impl Budget {
    pub(super) fn reserve(self: &Arc<Self>, bytes: usize) -> Option<Reservation> {
        // Allow one large paste on an idle pipe. Charge even inline writes
        // for their mailbox slot so a flood of tiny replies is bounded too.
        let bytes = bytes.saturating_add(size_of::<super::Message>()).min(LIMIT);
        let mut used = self.used.lock().unwrap();
        if *used + bytes > LIMIT {
            return None;
        }
        *used += bytes;
        Some(Reservation {
            budget: self.clone(),
            bytes,
        })
    }

    pub(super) fn wait_for_space(&self) {
        // A disconnected viewer must recheck ownership even if the pipe
        // never drains. Only the attachment worker waits, never the owner.
        let used = self.used.lock().unwrap();
        if *used > LIMIT / 2 {
            drop(self.writable.wait_timeout(used, Duration::from_millis(100)));
        }
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        let mut used = self.budget.used.lock().unwrap();
        *used -= self.bytes;
        if *used <= LIMIT / 2 && *used + self.bytes > LIMIT / 2 {
            self.budget.writable.notify_all();
        }
    }
}

#[test]
fn reservations_cover_inline_and_large_writes_and_release_on_drop() {
    let budget = Arc::new(Budget::default());
    let small = budget.reserve(0).unwrap();
    assert!(budget.reserve(LIMIT).is_none());
    drop(small);
    let paste = budget.reserve(LIMIT + 1).unwrap();
    assert!(budget.reserve(1).is_none());
    drop(paste);
    assert!(budget.reserve(1).is_some());
}
