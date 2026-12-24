//! Bounded handoff from each PTY owner to its attached viewer.

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, PoisonError};

use crate::session::TerminalUpdate;

struct State {
    updates: VecDeque<TerminalUpdate>,
    sender_closed: bool,
    receiver_closed: bool,
}

struct Queue {
    capacity: usize,
    state: Mutex<State>,
    readable: Condvar,
    writable: Condvar,
}

pub(crate) struct UpdateSender(Arc<Queue>);

/// The ordered, bounded update stream for one attachment.
pub struct UpdateReceiver(Arc<Queue>);

pub struct Backpressure(WaitFor);

enum WaitFor {
    Output(Arc<Queue>),
    Input(crate::io_thread::IoWriter),
}

pub(crate) fn channel(capacity: usize) -> (UpdateSender, UpdateReceiver) {
    let queue = Arc::new(Queue {
        capacity,
        state: Mutex::new(State {
            updates: VecDeque::with_capacity(capacity),
            sender_closed: false,
            receiver_closed: false,
        }),
        readable: Condvar::new(),
        writable: Condvar::new(),
    });
    (UpdateSender(Arc::clone(&queue)), UpdateReceiver(queue))
}

impl UpdateSender {
    pub(crate) fn backpressure(&self) -> Option<Backpressure> {
        let state = self.0.state.lock().unwrap_or_else(PoisonError::into_inner);
        (!state.receiver_closed && state.updates.len() == self.0.capacity)
            .then(|| Backpressure(WaitFor::Output(Arc::clone(&self.0))))
    }

    pub(crate) fn is_connected(&self) -> bool {
        !self
            .0
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .receiver_closed
    }

    /// The owner serializes producers and checks for backpressure under the
    /// terminal lock before publishing. In between, only the reader can drain.
    pub(crate) fn push(&self, update: impl FnOnce() -> TerminalUpdate) -> bool {
        let mut state = self.0.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.receiver_closed {
            return false;
        }
        assert!(
            state.updates.len() < self.0.capacity,
            "update published without space"
        );
        state.updates.push_back(update());
        drop(state);
        self.0.readable.notify_one();
        true
    }
}

impl Backpressure {
    pub(crate) fn input(writer: crate::io_thread::IoWriter) -> Self {
        Self(WaitFor::Input(writer))
    }

    pub(crate) fn wait(self) {
        let queue = match self.0 {
            WaitFor::Input(writer) => return writer.wait_for_space(),
            WaitFor::Output(queue) => queue,
        };
        let state = queue.state.lock().unwrap_or_else(PoisonError::into_inner);
        drop(queue.writable.wait_while(state, |state| {
            !state.sender_closed && !state.receiver_closed && state.updates.len() == queue.capacity
        }));
    }
}

impl Iterator for UpdateReceiver {
    type Item = TerminalUpdate;

    fn next(&mut self) -> Option<Self::Item> {
        let state = self.0.state.lock().unwrap_or_else(PoisonError::into_inner);
        let mut state = self
            .0
            .readable
            .wait_while(state, |state| {
                state.updates.is_empty() && !state.sender_closed
            })
            .unwrap_or_else(PoisonError::into_inner);
        let was_full = state.updates.len() == self.0.capacity;
        let update = state.updates.pop_front();
        drop(state);
        if was_full {
            self.0.writable.notify_all();
        }
        update
    }
}

impl UpdateReceiver {
    /// Take the next queued update without waiting for the PTY.
    pub(crate) fn try_next(&mut self) -> Option<TerminalUpdate> {
        let mut state = self.0.state.lock().unwrap_or_else(PoisonError::into_inner);
        let was_full = state.updates.len() == self.0.capacity;
        let update = state.updates.pop_front();
        drop(state);
        if was_full {
            self.0.writable.notify_all();
        }
        update
    }
}

impl Drop for UpdateSender {
    fn drop(&mut self) {
        self.0
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .sender_closed = true;
        self.0.readable.notify_one();
        self.0.writable.notify_all();
    }
}

impl Drop for UpdateReceiver {
    fn drop(&mut self) {
        let mut state = self.0.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.receiver_closed = true;
        state.updates.clear();
        drop(state);
        self.0.writable.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn output() -> TerminalUpdate {
        TerminalUpdate::Output(Box::from(&b"x"[..]))
    }

    #[test]
    fn a_stalled_receiver_blocks_producers_until_it_drains() {
        let (sender, mut receiver) = channel(1);
        assert!(sender.push(output));
        let blocked = sender.backpressure().expect("queue is full");
        let (done, result) = std::sync::mpsc::channel();
        let producer = std::thread::spawn(move || {
            blocked.wait();
            done.send(sender.push(output)).unwrap();
        });
        assert!(result.recv_timeout(Duration::from_millis(20)).is_err());
        assert!(receiver.next().is_some());
        result.recv_timeout(Duration::from_secs(2)).unwrap();
        producer.join().unwrap();
        assert!(receiver.next().is_some());
    }

    #[test]
    fn dropping_the_receiver_releases_waiting_producers() {
        let (sender, receiver) = channel(1);
        assert!(sender.push(output));
        let blocked = sender.backpressure().unwrap();
        drop(receiver);
        let (done, result) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            blocked.wait();
            done.send(sender.push(output)).unwrap();
        });
        assert!(!result.recv_timeout(Duration::from_secs(2)).unwrap());
    }

    #[test]
    fn dropping_the_sender_ends_the_receiver() {
        let (sender, mut receiver) = channel(1);
        assert!(sender.push(output));
        drop(sender);
        assert!(receiver.next().is_some());
        assert!(receiver.next().is_none());
    }
}
