//! Where the fingers are now, for a view that wants more from two of them than
//! a pinch, such as rotating or tilting a map. GPUI keeps raw touches to itself.

use std::sync::Mutex;

static DOWN: Mutex<Vec<(i32, f32, f32)>> = Mutex::new(Vec::new());

/// The fingers on the screen, in logical pixels, first one down first.
pub fn down() -> Vec<(f32, f32)> {
    let down = DOWN.lock().unwrap_or_else(|e| e.into_inner());
    down.iter().map(|(_, x, y)| (*x, *y)).collect()
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) fn note(id: i32, ending: bool, x: f32, y: f32) {
    let mut down = DOWN.lock().unwrap_or_else(|e| e.into_inner());
    if ending {
        down.retain(|finger| finger.0 != id);
    } else if let Some(finger) = down.iter_mut().find(|finger| finger.0 == id) {
        *finger = (id, x, y);
    } else {
        down.push((id, x, y));
    }
}
