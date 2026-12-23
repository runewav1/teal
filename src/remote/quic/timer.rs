//! Timer resolution for QUIC retransmission and acknowledgment deadlines.
//!
//! Tokio parks on a condition variable timeout. On Windows that timeout uses
//! the system timer tick, so a few-millisecond QUIC timer can take 15 ms.
//! Keep 1 ms resolution only while a QUIC peer or listener is alive.

pub(super) struct Resolution {
    #[cfg(windows)]
    active: bool,
}

impl Resolution {
    pub(super) fn acquire() -> Self {
        #[cfg(windows)]
        {
            use windows::Win32::Media::timeBeginPeriod;
            // winmm reserves the resolution until the matching end call.
            // SAFETY: timeBeginPeriod has no pointer parameters and may be
            // called from any thread; success is paired with timeEndPeriod.
            let active = unsafe { timeBeginPeriod(1) } == 0;
            Self { active }
        }
        #[cfg(not(windows))]
        {
            Self {}
        }
    }
}

impl Drop for Resolution {
    fn drop(&mut self) {
        #[cfg(windows)]
        if self.active {
            use windows::Win32::Media::timeEndPeriod;
            // SAFETY: balances a successful timeBeginPeriod(1) from acquire.
            unsafe {
                timeEndPeriod(1);
            }
        }
    }
}
