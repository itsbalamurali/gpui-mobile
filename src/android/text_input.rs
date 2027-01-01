//! UI-thread IME events are queued, then applied on GPUI's native thread.

use gpui::{
    DispatchEventResult, KeyDownEvent, Keystroke, Modifiers, PlatformInput, PlatformInputHandler,
};
use parking_lot::Mutex;
use std::{
    cell::RefCell,
    collections::VecDeque,
    ops::Range,
    rc::Rc,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};

static SESSION: AtomicU64 = AtomicU64::new(0);
static COMPOSING: AtomicBool = AtomicBool::new(false);
static EVENTS: Mutex<VecDeque<Event>> = Mutex::new(VecDeque::new());

/// Whether the host keeps a copy of the focused field for the keyboard to read
/// (see [`super::host::enable_ime_mirror`]).
pub(super) static MIRRORED: AtomicBool = AtomicBool::new(false);
static MIRROR: Mutex<Mirror> = Mutex::new(Mirror::new());

enum Event {
    Input(ImeEvent),
    Edit(ImeEdit),
}

/// One edit of the host's copy of the field. All offsets count UTF-16 units.
pub struct ImeEdit {
    pub session: u64,
    /// Counts the edits of this session, from 1.
    pub seq: u64,
    /// The last state from us that the host had taken over when it made the edit.
    pub sync: u64,
    /// What `text` replaces, in the text before the edit.
    pub range: Range<usize>,
    pub text: String,
    /// In the text after the edit, like `marked`.
    pub selection: Range<usize>,
    pub marked: Option<Range<usize>>,
}

/// What the host's copy of the field holds, as far as we know.
struct Mirror {
    sync: u64,
    seq: u64,
    text: String,
    selection: Range<usize>,
    /// False until the host has our first state, and after an edit that was made on
    /// an outdated copy.
    known: bool,
}

impl Mirror {
    const fn new() -> Self {
        Self {
            sync: 0,
            seq: 0,
            text: String::new(),
            selection: 0..0,
            known: false,
        }
    }
}

pub(super) struct ImeEvent {
    pub session: u64,
    pub kind: i32,
    pub text: String,
    pub start: usize,
    pub end: usize,
}

pub(super) fn new_session() -> u64 {
    let session = SESSION.fetch_add(1, Ordering::AcqRel) + 1;
    EVENTS.lock().clear();
    COMPOSING.store(false, Ordering::Release);
    *MIRROR.lock() = Mirror::new();
    session
}

pub(super) fn enqueue(event: ImeEvent) {
    if event.session == SESSION.load(Ordering::Acquire) {
        EVENTS.lock().push_back(Event::Input(event));
        crate::mark_text_input_dirty();
    }
}

pub(super) fn enqueue_edit(edit: ImeEdit) {
    if edit.session == SESSION.load(Ordering::Acquire) {
        EVENTS.lock().push_back(Event::Edit(edit));
        crate::mark_text_input_dirty();
    }
}

pub(super) fn drain(
    slot: &Rc<RefCell<Option<PlatformInputHandler>>>,
    input: &mut dyn FnMut(PlatformInput) -> DispatchEventResult,
) {
    let events = std::mem::take(&mut *EVENTS.lock());
    for event in events {
        let event = match event {
            Event::Input(event) => event,
            Event::Edit(edit) => {
                if edit.session == SESSION.load(Ordering::Acquire) {
                    let handler = slot.borrow_mut().take();
                    if let Some(mut handler) = handler {
                        apply(&mut handler, edit);
                        restore(slot, handler);
                    } else {
                        let mut mirror = MIRROR.lock();
                        mirror.seq = edit.seq;
                        mirror.known = false;
                    }
                }
                continue;
            }
        };
        if event.session != SESSION.load(Ordering::Acquire) {
            continue;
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
                COMPOSING.store(true, Ordering::Release);
                handler.replace_and_mark_text_in_range(
                    None,
                    &event.text,
                    Some(event.start..event.end),
                );
            }
            1 => {
                COMPOSING.store(false, Ordering::Release);
                handler.replace_text_in_range(None, &event.text);
                handler.unmark_text();
            }
            2 | 3 => {
                if let Some(selection) = handler.selected_text_range(false) {
                    let mut adjusted = None;
                    if let Some(text) = handler.text_for_range(0..usize::MAX, &mut adjusted) {
                        let range = deletion_range(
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
        let mut current = slot.borrow_mut();
        if current.is_none() {
            *current = Some(handler);
        }
    }
}

/// Puts a handler back, unless a GPUI update has set another one meanwhile.
fn restore(slot: &Rc<RefCell<Option<PlatformInputHandler>>>, handler: PlatformInputHandler) {
    let mut current = slot.borrow_mut();
    if current.is_none() {
        *current = Some(handler);
    }
}

fn field_text(handler: &mut PlatformInputHandler) -> Option<String> {
    handler.text_for_range(0..usize::MAX, &mut None)
}

fn apply(handler: &mut PlatformInputHandler, edit: ImeEdit) {
    let session = edit.session;
    // Not locked while GPUI runs: an edit can close the field, and that starts a
    // new session.
    let mut mirror = std::mem::replace(&mut *MIRROR.lock(), Mirror::new());
    mirror.seq = edit.seq;
    apply_to(handler, edit, &mut mirror);
    if session == SESSION.load(Ordering::Acquire) {
        *MIRROR.lock() = mirror;
    }
}

fn apply_to(handler: &mut PlatformInputHandler, edit: ImeEdit, mirror: &mut Mirror) {
    let was_composing = COMPOSING.swap(edit.marked.is_some(), Ordering::AcqRel);

    if edit.sync != mirror.sync
        || !mirror.known
        || field_text(handler).as_ref() != Some(&mirror.text)
    {
        // The field changed by other means while this edit was under way, so its
        // offsets are meaningless. Keep what was typed, at the cursor; the host
        // gets the result.
        mirror.known = false;
        COMPOSING.store(false, Ordering::Release);
        if was_composing {
            handler.unmark_text();
        }
        if let Some(selection) = handler.selected_text_range(false) {
            let at = stale_range(selection.range, edit.range.len());
            if !at.is_empty() || !edit.text.is_empty() {
                handler.replace_text_in_range(Some(at), &edit.text);
            }
        }
        return;
    }

    let text = splice(&mirror.text, &edit.range, &edit.text);
    let changed = !edit.range.is_empty() || !edit.text.is_empty();
    if let Some(marked) = &edit.marked {
        let inserted = edit.range.start..edit.range.start + edit.text.encode_utf16().count();
        let old = if !changed {
            marked.clone()
        } else if marked.start <= inserted.start && inserted.end <= marked.end {
            marked.start..marked.end - inserted.len() + edit.range.len()
        } else {
            handler.replace_text_in_range(Some(edit.range), &edit.text);
            marked.clone()
        };
        let selected = edit.selection.start.saturating_sub(marked.start)
            ..edit.selection.end.saturating_sub(marked.start);
        handler.replace_and_mark_text_in_range(
            Some(old),
            &text[bytes(&text, marked)],
            Some(selected),
        );
    } else {
        if changed {
            handler.replace_text_in_range(Some(edit.range), &edit.text);
        }
        if was_composing {
            handler.unmark_text();
        }
    }
    // A field may refuse an edit, for example a line break that submits it. Then
    // the selection does not apply either, and `sync` corrects the host.
    let selected = handler.selected_text_range(false).map(|s| s.range);
    if selected.as_ref() != Some(&edit.selection) && field_text(handler).as_ref() == Some(&text) {
        handler.set_selected_text_range(edit.selection.clone());
    }
    mirror.text = text;
    mirror.selection = edit.selection;
}

/// Tells the host what the field holds, if that is not what its copy holds. A client
/// of the text callback has no handler, so the host never starts a copy for it.
pub(super) fn sync(slot: &Rc<RefCell<Option<PlatformInputHandler>>>) {
    // Edits still in the queue would make the host refuse it.
    if !MIRRORED.load(Ordering::Acquire) || !EVENTS.lock().is_empty() {
        return;
    }
    let handler = slot.borrow_mut().take();
    let Some(mut handler) = handler else {
        return;
    };
    let selection = handler.selected_text_range(false).map(|s| s.range);
    let state = field_text(&mut handler).zip(selection);
    restore(slot, handler);
    let Some((text, selection)) = state else {
        return;
    };
    let mut mirror = MIRROR.lock();
    if mirror.known && mirror.text == text && mirror.selection == selection {
        return;
    }
    mirror.sync += 1;
    mirror.known = true;
    super::jni::sync_input(
        SESSION.load(Ordering::Acquire),
        mirror.seq,
        mirror.sync,
        &text,
        &selection,
    );
    mirror.text = text;
    mirror.selection = selection;
}

/// The byte range of a UTF-16 range, clamped to the text.
fn bytes(text: &str, range: &Range<usize>) -> Range<usize> {
    let at = |offset: usize| {
        let mut units = 0;
        for (byte, ch) in text.char_indices() {
            if units >= offset {
                return byte;
            }
            units += ch.len_utf16();
        }
        text.len()
    };
    let start = at(range.start);
    start..at(range.end).max(start)
}

fn splice(text: &str, range: &Range<usize>, new: &str) -> String {
    let mut text = text.to_owned();
    text.replace_range(bytes(&text, range), new);
    text
}

/// What an edit made on an outdated copy replaces: the selection, or else as
/// much before the cursor as it removed.
fn stale_range(selection: Range<usize>, removed: usize) -> Range<usize> {
    if selection.is_empty() {
        selection.start.saturating_sub(removed)..selection.end
    } else {
        selection
    }
}

pub(super) fn finish_composition(slot: &Rc<RefCell<Option<PlatformInputHandler>>>) {
    if !COMPOSING.swap(false, Ordering::AcqRel) {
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

/// Android offers deletion in either UTF-16 units or Unicode code points.
/// Round UTF-16 endpoints outwards so a surrogate pair is never split.
fn deletion_range(
    text: &str,
    selection: std::ops::Range<usize>,
    before: usize,
    after: usize,
    code_points: bool,
) -> std::ops::Range<usize> {
    let mut boundaries = vec![0];
    for ch in text.chars() {
        boundaries.push(boundaries.last().unwrap() + ch.len_utf16());
    }
    let length = *boundaries.last().unwrap();
    if code_points {
        let start_index = boundaries.partition_point(|offset| *offset < selection.start);
        let end_index = boundaries.partition_point(|offset| *offset < selection.end);
        boundaries[start_index.saturating_sub(before)]
            ..boundaries[end_index.saturating_add(after).min(boundaries.len() - 1)]
    } else {
        let start = selection.start.saturating_sub(before);
        let end = selection.end.saturating_add(after).min(length);
        let start_index = boundaries
            .partition_point(|offset| *offset <= start)
            .saturating_sub(1);
        let end_index = boundaries.partition_point(|offset| *offset < end);
        boundaries[start_index]..boundaries[end_index]
    }
}

#[cfg(test)]
mod tests {
    use super::{deletion_range, forward_legacy_text, splice, stale_range};

    #[test]
    fn edits_count_utf16_units() {
        assert_eq!(splice("你😀好", &(1..3), "x"), "你x好");
        assert_eq!(splice("a😀", &(3..3), "b"), "a😀b");
        assert_eq!(splice("ab", &(1..9), ""), "a");
    }

    #[test]
    fn stale_edits_apply_at_the_cursor() {
        assert_eq!(stale_range(5..5, 2), 3..5);
        assert_eq!(stale_range(1..1, 2), 0..1);
        assert_eq!(stale_range(1..4, 2), 1..4);
    }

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
        assert_eq!(deletion_range("你😀好", 3..3, 1, 0, false), 1..3);
        assert_eq!(deletion_range("你😀好", 1..1, 0, 1, false), 1..3);
        assert_eq!(deletion_range("你😀好", 3..3, 2, 0, true), 0..3);
        assert_eq!(deletion_range("你😀好", 1..1, 0, 2, true), 1..4);
        assert_eq!(deletion_range("你😀好", 0..0, 99, 99, true), 0..4);
    }
}
