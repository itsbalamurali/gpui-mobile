//! Real mice and touchpads: Android motion events become GPUI mouse events.
//!
//! Android reports buttons twice, in the action and in the button state, and the order
//! differs between devices. Only the state is used: every change of it is a press or a release.

use gpui::{Modifiers, MouseButton, Pixels, PlatformInput, Point, ScrollDelta, TouchPhase};
use std::time::{Duration, Instant};

/// Lines per notch of a wheel, as desktop platforms do.
const NOTCH: f32 = 3.0;
const MULTI_CLICK: Duration = Duration::from_millis(400);
const MULTI_CLICK_SLOP: f32 = 5.0;
/// The back and forward buttons are left out: Android turns them into keys.
const BUTTONS: [(u32, MouseButton); 3] = [
    (1, MouseButton::Left),
    (2, MouseButton::Right),
    (4, MouseButton::Middle),
];

/// One motion event of a pointing device, in physical pixels.
#[derive(Clone, Copy, Debug, Default)]
pub struct MouseInput {
    pub x: f32,
    pub y: f32,
    /// `AMOTION_EVENT_BUTTON_*` bits held after this event.
    pub buttons: u32,
    /// Wheel notches, positive to the right and away from the user.
    pub scroll: (f32, f32),
    /// `AMETA_*` bits.
    pub meta: u32,
}

#[derive(Default)]
pub struct Mouse {
    held: u32,
    position: Point<Pixels>,
    last: Option<(MouseButton, Instant, Point<Pixels>)>,
    clicks: usize,
}

impl Mouse {
    pub fn events(&mut self, input: MouseInput, scale: f32, now: Instant) -> Vec<PlatformInput> {
        let position = gpui::point(gpui::px(input.x / scale), gpui::px(input.y / scale));
        let modifiers = Modifiers {
            shift: input.meta & 0x1 != 0,
            alt: input.meta & 0x2 != 0,
            control: input.meta & 0x1000 != 0,
            platform: input.meta & 0x10000 != 0,
            function: false,
        };
        let mut out = Vec::new();
        if input.scroll != (0.0, 0.0) {
            let (x, y) = input.scroll;
            out.push(PlatformInput::Scroll(gpui::ScrollEvent {
                position,
                delta: ScrollDelta::Lines(gpui::point(-x * NOTCH, y * NOTCH)),
                modifiers,
                touch_phase: TouchPhase::Moved,
                source: gpui::ScrollSource::Pointer,
            }));
            return out;
        }
        if position != self.position {
            self.position = position;
            let pressed_button = BUTTONS
                .iter()
                .find(|(bit, _)| self.held & bit != 0)
                .map(|b| b.1);
            out.push(PlatformInput::MouseMove(gpui::MouseMoveEvent {
                position,
                pressed_button,
                modifiers,
            }));
        }
        let changed = self.held ^ input.buttons;
        self.held = input.buttons;
        for (bit, button) in BUTTONS {
            if changed & bit == 0 {
                continue;
            }
            if input.buttons & bit == 0 {
                let event = gpui::MouseUpEvent {
                    button,
                    position,
                    modifiers,
                    click_count: self.clicks.max(1),
                };
                out.push(PlatformInput::MouseUp(event));
                continue;
            }
            let near = |p: Point<Pixels>| {
                (p.x - position.x)
                    .as_f32()
                    .hypot((p.y - position.y).as_f32())
                    <= MULTI_CLICK_SLOP
            };
            let again = self.last.is_some_and(|(b, at, p)| {
                b == button && now.duration_since(at) < MULTI_CLICK && near(p)
            });
            self.clicks = if again { self.clicks + 1 } else { 1 };
            self.last = Some((button, now, position));
            out.push(PlatformInput::MouseDown(gpui::MouseDownEvent {
                button,
                position,
                modifiers,
                click_count: self.clicks,
                first_mouse: false,
            }));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn show(events: Vec<PlatformInput>) -> String {
        let one = |e: &PlatformInput| match e {
            PlatformInput::MouseMove(e) => {
                format!("move {:?} {}", e.pressed_button, e.position.x.as_f32())
            }
            PlatformInput::MouseDown(e) => format!("down {:?} {}", e.button, e.click_count),
            PlatformInput::MouseUp(e) => format!("up {:?} {}", e.button, e.click_count),
            PlatformInput::Scroll(e) => format!("{:?} {:?}", e.delta, e.source),
            _ => "?".into(),
        };
        events.iter().map(one).collect::<Vec<_>>().join(", ")
    }

    #[test]
    fn button_state_decides_presses_and_releases() {
        let (mut mouse, t) = (Mouse::default(), Instant::now());
        let mut step = |x: f32, buttons: u32, ms: u64| {
            show(mouse.events(
                MouseInput {
                    x,
                    buttons,
                    ..Default::default()
                },
                2.0,
                t + Duration::from_millis(ms),
            ))
        };
        assert_eq!(step(20., 0, 0), "move None 10");
        assert_eq!(step(20., 1, 1), "down Left 1");
        // ACTION_BUTTON_PRESS repeats what ACTION_DOWN said.
        assert_eq!(step(20., 1, 1), "");
        assert_eq!(step(40., 1, 2), "move Some(Left) 20");
        assert_eq!(step(40., 3, 3), "down Right 1");
        assert_eq!(step(40., 1, 4), "up Right 1");
        assert_eq!(step(40., 0, 5), "up Left 1");
        assert_eq!(step(40., 8, 6), "");
        // Double and triple clicks, then one that came too late.
        assert_eq!(step(40., 1, 100), "down Left 1");
        step(40., 0, 101);
        assert_eq!(step(42., 1, 200), "move None 21, down Left 2");
        assert_eq!(step(42., 0, 201), "up Left 2");
        assert_eq!(step(42., 1, 300), "down Left 3");
        step(42., 0, 301);
        assert_eq!(step(42., 1, 900), "down Left 1");
    }

    #[test]
    fn wheel_moves_three_lines() {
        let input = MouseInput {
            scroll: (0.0, 1.0),
            ..Default::default()
        };
        let mut events = Mouse::default().events(input, 1.0, Instant::now());
        let Some(PlatformInput::Scroll(e)) = events.pop() else {
            panic!()
        };
        assert!(
            matches!(e.delta, ScrollDelta::Lines(p) if p.y == 3.0)
                && e.source == gpui::ScrollSource::Pointer
        );
    }
}
