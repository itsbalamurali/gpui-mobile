//! UI-thread IME events are queued, then applied on GPUI's native thread.

use gpui::{
    DispatchEventResult, KeyDownEvent, Keystroke, Modifiers, PlatformInput, PlatformInputHandler,
};
use mobile_ime_core::{ime_delete_surrounding_range, Focus, Lease, Owner};
use parking_lot::Mutex;
use std::{cell::RefCell, collections::VecDeque, rc::Rc};

struct SessionState {
    focus: Focus,
    next_activation: u64,
    composing: bool,
    events: VecDeque<ImeEvent>,
}

impl SessionState {
    const fn new() -> Self {
        Self {
            focus: Focus::new(),
            next_activation: 0,
            composing: false,
            events: VecDeque::new(),
        }
    }

    fn start_session(&mut self) -> Lease {
        self.next_activation = self.next_activation.wrapping_add(1);
        let owner = Owner {
            window: 0,
            editor: 0,
            activation: self.next_activation,
        };
        let lease = self.focus.activate(owner);
        self.events.clear();
        self.composing = false;
        lease
    }

    fn current_lease(&self) -> Option<Lease> {
        self.focus.current()
    }

    fn enqueue(&mut self, event: ImeEvent) -> bool {
        if self
            .current_lease()
            .is_some_and(|lease| lease.generation() == event.session)
        {
            self.events.push_back(event);
            true
        } else {
            false
        }
    }
}

static STATE: Mutex<SessionState> = Mutex::new(SessionState::new());

pub(super) struct ImeEvent {
    pub session: u64,
    pub kind: i32,
    pub text: String,
    pub start: usize,
    pub end: usize,
}

pub(super) fn new_session() -> u64 {
    STATE.lock().start_session().generation()
}

pub(super) fn enqueue(event: ImeEvent) {
    if STATE.lock().enqueue(event) {
        crate::mark_text_input_dirty();
    }
}

pub(super) fn drain(
    slot: &Rc<RefCell<Option<PlatformInputHandler>>>,
    input: &mut dyn FnMut(PlatformInput) -> DispatchEventResult,
) {
    let (lease, events) = {
        let mut state = STATE.lock();
        let lease = state.current_lease();
        let events = std::mem::take(&mut state.events);
        (lease, events)
    };
    let Some(lease) = lease else {
        return;
    };
    for event in events {
        {
            let state = STATE.lock();
            let current_owner = state.current_lease().map(Lease::owner);
            if event.session != lease.generation() || !state.focus.accepts(lease, current_owner) {
                continue;
            }
        }
        if event.kind == 4 {
            finish_composition(slot);
            input(PlatformInput::KeyDown(KeyDownEvent {
                keystroke: Keystroke {
                    key: "escape".into(),
                    key_char: None,
                    modifiers: Modifiers::default(),
                },
                is_held: false,
                prefer_character_input: false,
            }));
            continue;
        }
        // No RefCell borrow spans a GPUI update (which may replace the handler).
        let Some(mut handler) = slot.borrow_mut().take() else {
            forward_legacy_text(event.kind, &event.text, event.start, |text| {
                crate::dispatch_text_input(text);
            });
            continue;
        };
        match event.kind {
            0 => {
                STATE.lock().composing = true;
                handler.replace_and_mark_text_in_range(
                    None,
                    &event.text,
                    Some(event.start..event.end),
                );
            }
            1 => {
                STATE.lock().composing = false;
                handler.replace_text_in_range(None, &event.text);
                handler.unmark_text();
            }
            2 | 3 => {
                if let Some(selection) = handler.selected_text_range(false) {
                    let mut adjusted = None;
                    if let Some(text) = handler.text_for_range(0..usize::MAX, &mut adjusted) {
                        let range = ime_delete_surrounding_range(
                            &text,
                            selection.range,
                            event.start,
                            event.end,
                            event.kind == 3,
                        );
                        handler.replace_text_in_range(Some(range), "");
                    }
                }
            }
            _ => {}
        }
        // Restore only if the callback did not switch to a different input handler.
        let still_active = {
            let state = STATE.lock();
            state
                .focus
                .accepts(lease, state.current_lease().map(Lease::owner))
        };
        if still_active {
            let mut current = slot.borrow_mut();
            if current.is_none() {
                *current = Some(handler);
            }
        }
    }
}

pub(super) fn finish_composition(slot: &Rc<RefCell<Option<PlatformInputHandler>>>) {
    let was_composing = {
        let mut state = STATE.lock();
        std::mem::replace(&mut state.composing, false)
    };
    if !was_composing {
        return;
    }
    let handler = slot.borrow_mut().take();
    if let Some(mut handler) = handler {
        handler.unmark_text();
        let mut current = slot.borrow_mut();
        if current.is_none() {
            *current = Some(handler);
        }
    }
    super::jni::reset_keyboard_composition();
}

/// Reset any active composition and advance the IME session when the focused
/// GPUI input handler changes so queued events from the previous field cannot
/// leak into the next field.
pub(super) fn reset_for_handler_change(slot: &Rc<RefCell<Option<PlatformInputHandler>>>) {
    finish_composition(slot);
    let _ = new_session();
}

/// Keep the original TextInput callback contract for clients without a platform
/// input handler. Its backspace sentinel deletes one character per callback;
/// exact UTF-16 ranges and forward deletion require PlatformInputHandler.
fn forward_legacy_text(kind: i32, text: &str, before: usize, mut dispatch: impl FnMut(&str)) {
    match kind {
        1 => dispatch(text),
        2 | 3 => {
            for _ in 0..before {
                dispatch("\x08");
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::{forward_legacy_text, ImeEvent, SessionState};
    use mobile_ime_core::ime_delete_surrounding_range;

    #[test]
    fn legacy_inputs_receive_commits_and_backspace_sentinels() {
        let mut received = Vec::new();
        for (kind, text, before) in [(0, "ni", 0), (1, "你", 0), (2, "", 1), (3, "", 2)] {
            forward_legacy_text(kind, text, before, |text| received.push(text.to_owned()));
        }
        assert_eq!(received, vec!["你", "\x08", "\x08", "\x08"]);
    }

    #[test]
    fn deletion_preserves_surrogate_pairs() {
        assert_eq!(
            ime_delete_surrounding_range("你😀好", 3..3, 1, 0, false),
            1..3
        );
        assert_eq!(
            ime_delete_surrounding_range("你😀好", 1..1, 0, 1, false),
            1..3
        );
        assert_eq!(
            ime_delete_surrounding_range("你😀好", 3..3, 2, 0, true),
            0..3
        );
        assert_eq!(
            ime_delete_surrounding_range("你😀好", 1..1, 0, 2, true),
            1..4
        );
        assert_eq!(
            ime_delete_surrounding_range("你😀好", 0..0, 99, 99, true),
            0..4
        );
    }

    #[test]
    fn new_session_drops_stale_events_and_invalidates_old_lease() {
        let mut state = SessionState::new();
        let first = state.start_session();
        assert!(state.enqueue(ImeEvent {
            session: first.generation(),
            kind: 0,
            text: "한".into(),
            start: 1,
            end: 1,
        }));
        let second = state.start_session();
        assert_ne!(first.generation(), second.generation());
        assert!(state.events.is_empty());
        assert!(!state.enqueue(ImeEvent {
            session: first.generation(),
            kind: 1,
            text: "한".into(),
            start: 1,
            end: 1,
        }));
        assert!(!state
            .focus
            .accepts(first, state.current_lease().map(|l| l.owner())));
        assert!(state
            .focus
            .accepts(second, state.current_lease().map(|l| l.owner())));
    }
}
