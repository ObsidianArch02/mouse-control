//! Producers update the held buttons and send their transitions under one lock.
//! Only the consumer touches Core Graphics. No sender waits for a queue slot in
//! the event tap, and every admitted press reserves space for its release.
use super::{CGEventFlags, KeyAction, MODIFIER_KEYCODES, PressedKey};
use crate::{log_debug, log_info};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

const MAX_PENDING: usize = 128;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ButtonId {
    pub sender: u64,
    pub number: u32,
}

impl PressedKey {
    fn main_modifier(self) -> CGEventFlags {
        match self.action {
            KeyAction::Keyboard { keycode } => MODIFIER_KEYCODES
                .iter()
                .find(|(_, code)| *code == keycode)
                .map_or(0, |(flag, _)| *flag),
            KeyAction::Media { .. } => 0,
        }
    }

    fn flags(self) -> CGEventFlags {
        self.modifiers | self.main_modifier()
    }
}

#[derive(Default)]
pub(super) struct Delay {
    epoch: AtomicU64,
    lock: Mutex<()>,
    wake: Condvar,
}

impl Delay {
    fn cancel(&self) {
        let _guard = self.lock.lock().unwrap();
        self.epoch.fetch_add(1, Ordering::Release);
        self.wake.notify_all();
    }

    fn wait(&self, epoch: u64, ms: u32) {
        if ms > 0 {
            let _result = self
                .wake
                .wait_timeout_while(
                    self.lock.lock().unwrap(),
                    Duration::from_millis(ms.into()),
                    |_| self.epoch.load(Ordering::Acquire) == epoch,
                )
                .unwrap();
        }
    }
}

#[derive(Debug)]
pub(super) struct Step {
    down: bool,
    main: Option<KeyAction>,
    before: CGEventFlags,
    after: CGEventFlags,
    delay_ms: u32,
    epoch: u64,
}

impl Step {
    pub(super) fn emit(&self, delay: &Delay, mut send: impl FnMut(KeyAction, bool, CGEventFlags)) {
        let mut flags = self.before;
        if self.down {
            for (flag, keycode) in MODIFIER_KEYCODES {
                if self.after & !flags & flag != 0 {
                    flags |= flag;
                    send(KeyAction::Keyboard { keycode }, true, flags);
                }
            }
            if let Some(main) = self.main {
                if flags != self.before {
                    delay.wait(self.epoch, self.delay_ms);
                }
                send(main, true, flags);
            }
        } else {
            if let Some(main) = self.main {
                send(main, false, flags);
            }
            for (flag, keycode) in MODIFIER_KEYCODES.into_iter().rev() {
                if flags & !self.after & flag != 0 {
                    flags &= !flag;
                    send(KeyAction::Keyboard { keycode }, false, flags);
                }
            }
        }
        debug_assert_eq!(flags, self.after);
    }
}

pub(super) enum Job {
    Step(Step),
    Flush(flume::Sender<()>),
}

#[derive(Default)]
struct State {
    held: Vec<(ButtonId, PressedKey)>,
    // Remember whether to consume a future physical up after a synthesized
    // release, or to forward it after a native click. Exact matches take
    // priority over the fallback for a missing sender.
    pending_up: Vec<(ButtonId, bool)>,
    stopped: bool,
}

impl State {
    fn begin_press(&mut self, id: ButtonId) -> bool {
        // If a timeout hid the original physical up, a new down supersedes
        // that release even when the new profile leaves the button unmapped.
        self.pending_up.retain(|&(pending, _)| pending != id);
        self.held.iter().any(|(held, _)| *held == id)
    }

    fn expect_up(&mut self, id: ButtonId, consume: bool) {
        if self.pending_up.len() == MAX_PENDING {
            self.pending_up.remove(0);
        }
        self.pending_up.push((id, consume));
    }

    fn flags(&self) -> CGEventFlags {
        self.held
            .iter()
            .fold(0, |mask, (_, key)| mask | key.flags())
    }

    fn unique_action(&self, key: PressedKey) -> Option<KeyAction> {
        (key.main_modifier() == 0
            && !self
                .held
                .iter()
                .any(|(_, other)| other.action == key.action))
        .then_some(key.action)
    }
}

pub(super) struct Queue {
    state: Mutex<State>,
    tx: flume::Sender<Job>,
    pub(super) delay: Arc<Delay>,
}

impl Queue {
    pub(super) fn new() -> (Self, flume::Receiver<Job>) {
        let (tx, rx) = flume::bounded(MAX_PENDING + 1); // one shutdown barrier
        let queue = Self {
            state: Mutex::new(State::default()),
            tx,
            delay: Arc::default(),
        };
        (queue, rx)
    }

    pub(super) fn epoch(&self) -> u64 {
        self.delay.epoch.load(Ordering::Acquire)
    }

    pub(super) fn down(&self, id: ButtonId, key: PressedKey, delay_ms: u32, epoch: u64) -> bool {
        let mut state = self.state.lock().unwrap();
        if state.begin_press(id) {
            return true;
        }
        if state.stopped || epoch != self.epoch() {
            state.expect_up(id, false);
            return false;
        }
        if self.tx.len() + state.held.len() + 2 > MAX_PENDING {
            log_debug!("[buttons] queue full, passing through {id:?}");
            state.expect_up(id, false);
            return false;
        }
        let before = state.flags();
        let job = Step {
            down: true,
            main: state.unique_action(key),
            before,
            after: before | key.flags(),
            delay_ms,
            epoch,
        };
        if self.tx.try_send(Job::Step(job)).is_err() {
            state.expect_up(id, false);
            return false;
        }
        state.held.push((id, key));
        true
    }

    pub(super) fn unmapped_down(&self, id: ButtonId) -> bool {
        let mut state = self.state.lock().unwrap();
        if state.begin_press(id) {
            return true;
        }
        state.expect_up(id, false);
        false
    }

    fn release(&self, state: &mut State, index: usize) {
        let (_, key) = state.held.swap_remove(index);
        let after = state.flags();
        let job = Step {
            down: false,
            main: state.unique_action(key),
            before: after | key.flags(),
            after,
            delay_ms: 0,
            epoch: 0,
        };
        if self.tx.try_send(Job::Step(job)).is_err() {
            log_info!("[buttons] worker unavailable during release");
        }
    }

    pub(super) fn up(&self, id: ButtonId) -> bool {
        let mut state = self.state.lock().unwrap();
        if let Some(i) = state.held.iter().position(|(held, _)| *held == id) {
            self.release(&mut state, i);
            return true;
        }
        if let Some(i) = state
            .pending_up
            .iter()
            .position(|(pending, _)| *pending == id)
        {
            return state.pending_up.remove(i).1;
        }
        // Sender information may disappear on the up event. Never use the
        // previous mouse's VID/PID as a substitute for a known sender ID.
        let mut released = false;
        for i in (0..state.held.len()).rev() {
            let held = state.held[i].0;
            if held.number == id.number && (held.sender == 0 || id.sender == 0) {
                self.release(&mut state, i);
                released = true;
            }
        }
        released
    }

    pub(super) fn release_all(&self) {
        let mut state = self.state.lock().unwrap();
        self.delay.cancel();
        while let Some(&(id, _)) = state.held.last() {
            let i = state.held.len() - 1;
            self.release(&mut state, i);
            state.expect_up(id, true);
        }
    }

    pub(super) fn set_stopped(&self, stopped: bool) {
        let mut state = self.state.lock().unwrap();
        state.stopped = stopped;
        state.pending_up.clear();
        if stopped {
            self.delay.cancel();
        }
    }

    /// Only called after the tap is joined, never on its callback thread.
    pub(super) fn flush(&self) {
        let (done, ack) = flume::bounded(1);
        if self.tx.send(Job::Flush(done)).is_err() || ack.recv().is_err() {
            log_info!("[buttons] worker stopped before shutdown acknowledgement");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        K_CG_EVENT_FLAG_MASK_CONTROL as CTRL, K_CG_EVENT_FLAG_MASK_SHIFT as SHIFT, K_VK_CONTROL,
        K_VK_LEFT_ARROW, K_VK_RIGHT_ARROW, K_VK_SHIFT, parse_action,
    };
    use super::*;

    const A: ButtonId = ButtonId {
        sender: 100,
        number: 3,
    };
    const B: ButtonId = ButtonId {
        sender: 200,
        number: 3,
    };
    type Output = (KeyAction, bool, CGEventFlags);

    fn key(code: u16, down: bool, flags: CGEventFlags) -> Output {
        (KeyAction::Keyboard { keycode: code }, down, flags)
    }

    fn press(q: &Queue, id: ButtonId, action: &str) -> bool {
        q.down(id, parse_action(action).unwrap(), 0, q.epoch())
    }

    fn drain(q: &Queue, rx: &flume::Receiver<Job>) -> Vec<Output> {
        let mut output = Vec::new();
        for job in rx.try_iter() {
            let Job::Step(step) = job else {
                panic!("unexpected barrier");
            };
            step.emit(&q.delay, |k, d, f| output.push((k, d, f)));
        }
        output
    }

    #[test]
    fn down_up_pairs() {
        let (q, rx) = Queue::new();
        assert!(press(&q, A, "ctrl+right"));
        assert!(q.up(A));
        assert_eq!(
            drain(&q, &rx),
            [
                key(K_VK_CONTROL, true, CTRL),
                key(K_VK_RIGHT_ARROW, true, CTRL),
                key(K_VK_RIGHT_ARROW, false, CTRL),
                key(K_VK_CONTROL, false, 0)
            ]
        );
    }

    #[test]
    fn repeated_down_is_idempotent() {
        let (q, rx) = Queue::new();
        assert!(press(&q, A, "left"));
        assert!(press(&q, A, "right"));
        assert!(q.up(A));
        assert_eq!(
            drain(&q, &rx),
            [
                key(K_VK_LEFT_ARROW, true, 0),
                key(K_VK_LEFT_ARROW, false, 0)
            ]
        );
    }

    #[test]
    fn unexpected_up_is_safe() {
        let (q, rx) = Queue::new();
        assert!(!q.up(A));
        assert!(press(&q, B, "left"));
        assert!(!q.up(A));
        assert!(q.up(ButtonId { sender: 0, ..B }));
        assert!(!q.up(B));
        assert_eq!(drain(&q, &rx).len(), 2);
    }

    #[test]
    fn native_click_with_missing_sender_never_releases_a_different_mouse() {
        let unknown = ButtonId { sender: 0, ..A };
        for (mapped, native) in [(A, unknown), (unknown, A)] {
            let (q, rx) = Queue::new();
            assert!(press(&q, mapped, "right"));
            assert!(!q.unmapped_down(native));
            assert!(!q.up(native));
            assert_eq!(drain(&q, &rx), [key(K_VK_RIGHT_ARROW, true, 0)]);
            assert!(q.up(mapped));
            assert_eq!(drain(&q, &rx), [key(K_VK_RIGHT_ARROW, false, 0)]);
        }
    }

    #[test]
    fn unmapped_down_supersedes_a_missing_physical_up_after_reset() {
        let (q, rx) = Queue::new();
        assert!(press(&q, A, "left"));
        assert!(q.unmapped_down(A)); // repeat of a held mapping
        q.release_all();
        assert!(!q.unmapped_down(A));
        assert!(!q.up(A));
        assert_eq!(
            drain(&q, &rx),
            [
                key(K_VK_LEFT_ARROW, true, 0),
                key(K_VK_LEFT_ARROW, false, 0),
            ]
        );
    }

    #[test]
    fn old_epoch_passes_both_halves_of_a_new_click() {
        let (q, rx) = Queue::new();
        assert!(press(&q, A, "right"));
        let epoch = q.epoch();
        q.release_all();
        assert!(!q.down(A, parse_action("ctrl+left").unwrap(), 0, epoch));
        assert!(!q.up(A));
        assert_eq!(drain(&q, &rx).len(), 2);
    }

    #[test]
    fn release_all_clears_held() {
        let (q, rx) = Queue::new();
        let epoch = q.epoch();
        assert!(press(&q, A, "ctrl+shift"));
        q.release_all();
        q.release_all();
        assert!(q.up(A));
        assert!(!q.up(A));
        assert!(!q.down(A, parse_action("left").unwrap(), 0, epoch));
        assert_eq!(
            drain(&q, &rx),
            [
                key(K_VK_CONTROL, true, CTRL),
                key(K_VK_SHIFT, true, CTRL | SHIFT),
                key(K_VK_SHIFT, false, CTRL),
                key(K_VK_CONTROL, false, 0)
            ]
        );
    }

    #[test]
    fn same_button_two_devices_share_only_the_modifier_lifetime() {
        let (q, rx) = Queue::new();
        assert!(press(&q, A, "ctrl+left"));
        assert!(press(&q, B, "ctrl+right"));
        assert!(q.up(B));
        assert!(q.up(A));
        assert_eq!(
            drain(&q, &rx),
            [
                key(K_VK_CONTROL, true, CTRL),
                key(K_VK_LEFT_ARROW, true, CTRL),
                key(K_VK_RIGHT_ARROW, true, CTRL),
                key(K_VK_RIGHT_ARROW, false, CTRL),
                key(K_VK_LEFT_ARROW, false, CTRL),
                key(K_VK_CONTROL, false, 0)
            ]
        );
    }

    #[test]
    fn identical_shortcuts_wait_for_the_last_device() {
        let (q, rx) = Queue::new();
        assert!(press(&q, A, "right"));
        assert!(press(&q, B, "right"));
        assert!(q.up(B));
        assert_eq!(drain(&q, &rx), [key(K_VK_RIGHT_ARROW, true, 0)]);
        q.release_all();
        assert_eq!(drain(&q, &rx), [key(K_VK_RIGHT_ARROW, false, 0)]);
    }

    #[test]
    fn modifier_as_main_or_prefix_uses_the_same_state() {
        let (q, rx) = Queue::new();
        assert!(press(&q, A, "ctrl"));
        assert!(press(&q, B, "ctrl+right"));
        assert!(q.up(B));
        assert_eq!(
            drain(&q, &rx),
            [
                key(K_VK_CONTROL, true, CTRL),
                key(K_VK_RIGHT_ARROW, true, CTRL),
                key(K_VK_RIGHT_ARROW, false, CTRL)
            ]
        );
        assert!(q.up(A));
        assert_eq!(drain(&q, &rx), [key(K_VK_CONTROL, false, 0)]);
    }

    #[test]
    fn media_key_preserves_modifier_flags() {
        let (q, rx) = Queue::new();
        assert!(press(&q, A, "shift+volume_up"));
        assert!(q.up(A));
        let media = parse_action("volume_up").unwrap().action;
        assert_eq!(
            drain(&q, &rx),
            [
                key(K_VK_SHIFT, true, SHIFT),
                (media, true, SHIFT),
                (media, false, SHIFT),
                key(K_VK_SHIFT, false, 0)
            ]
        );
    }

    #[test]
    fn saturated_queue_reserves_all_releases_and_refuses_new_presses() {
        let (q, rx) = Queue::new();
        for _ in 0..MAX_PENDING / 2 - 2 {
            assert!(press(&q, A, "right"));
            assert!(q.up(A));
        }
        assert!(press(&q, A, "ctrl+right"));
        assert!(press(&q, B, "ctrl+left"));
        let extra = ButtonId { sender: 300, ..B };
        assert!(!press(&q, extra, "right"));
        assert!(!q.up(extra));
        q.release_all();
        assert_eq!(rx.len(), MAX_PENDING);
        let output = drain(&q, &rx);
        assert_eq!(output.last().unwrap(), &key(K_VK_CONTROL, false, 0));
        assert!(press(&q, extra, "right"));
        q.set_stopped(true);
        assert!(!press(&q, A, "left"));
        q.release_all();
        assert_eq!(
            drain(&q, &rx),
            [
                key(K_VK_RIGHT_ARROW, true, 0),
                key(K_VK_RIGHT_ARROW, false, 0)
            ]
        );
    }

    #[test]
    fn racing_reset_never_reverses_transitions() {
        let (q, rx) = Queue::new();
        let shortcut = parse_action("ctrl+right").unwrap();
        let mut count = 0usize;
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for _ in 0..2_000 {
                    q.release_all();
                }
            });
            for _ in 0..2_000 {
                if q.down(A, shortcut, 0, q.epoch()) {
                    q.up(A);
                    count += 1;
                }
                if rx.len() > 40 {
                    let steps = drain(&q, &rx);
                    assert_eq!(steps.len(), count * 4);
                    for events in steps.as_chunks::<4>().0 {
                        assert_eq!(
                            *events,
                            [
                                key(K_VK_CONTROL, true, CTRL),
                                key(K_VK_RIGHT_ARROW, true, CTRL),
                                key(K_VK_RIGHT_ARROW, false, CTRL),
                                key(K_VK_CONTROL, false, 0)
                            ]
                        );
                    }
                    count = 0;
                }
            }
        });
        q.release_all();
        assert_eq!(drain(&q, &rx).len(), count * 4);
    }
}
