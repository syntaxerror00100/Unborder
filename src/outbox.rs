//! Queue between the input hook and the network. Pushing never blocks.

use crate::proto::{Input, Msg};
use std::{
    collections::VecDeque,
    sync::{Condvar, Mutex},
    time::Duration,
};

#[derive(Default)]
pub struct Outbox {
    state: Mutex<State>,
    ready: Condvar,
}

#[derive(Default)]
struct State {
    queue: VecDeque<Msg>,
    closed: bool,
}

pub enum Next {
    Message(Msg),
    Idle,
    Closed,
}

impl Outbox {
    pub fn push(&self, message: Msg) {
        let mut state = self.state.lock().unwrap();
        // Only the latest pointer position matters. If the network falls behind, older
        // positions are dropped instead of being replayed as lag.
        if let (Msg::Input(Input::Move { .. }), Some(last @ Msg::Input(Input::Move { .. }))) =
            (&message, state.queue.back_mut())
        {
            *last = message;
            return;
        }
        state.queue.push_back(message);
        self.ready.notify_one();
    }

    pub fn pop(&self, timeout: Duration) -> Next {
        let state = self.state.lock().unwrap();
        let (mut state, _) = self
            .ready
            .wait_timeout_while(state, timeout, |s| s.queue.is_empty() && !s.closed)
            .unwrap();
        match state.queue.pop_front() {
            Some(message) => Next::Message(message),
            None if state.closed => Next::Closed,
            None => Next::Idle,
        }
    }

    /// Anything already queued is still delivered.
    pub fn close(&self) {
        self.state.lock().unwrap().closed = true;
        self.ready.notify_all();
    }

    /// Whether this side has ended the connection. Nothing that still arrives counts then.
    pub fn is_closed(&self) -> bool {
        self.state.lock().unwrap().closed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_consecutive_moves_are_merged() {
        let outbox = Outbox::default();
        let at = |x| Msg::Input(Input::Move { x, y: 0 });
        for m in [at(1), at(2), Msg::Lock, at(3), at(4), at(5)] {
            outbox.push(m);
        }
        outbox.close();
        let mut seen = vec![];
        while let Next::Message(m) = outbox.pop(Duration::ZERO) {
            seen.push(m);
        }
        assert_eq!(seen, [at(2), Msg::Lock, at(5)]);
    }
}
