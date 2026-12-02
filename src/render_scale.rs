//! Opt-in: render at a reduced resolution.
//!
//! Setting the environment variable `GPUI_RENDER_SCALE=NN`, or on Android the
//! system property `debug.gpui.render_scale` (for a run from the shell:
//! `adb shell setprop debug.gpui.render_scale 75`, read when the process
//! starts), makes the Android window render NN percent of its pixels per side
//! (`NN` in 50..=100, clamped) and have the compositor's scaler stretch the
//! result to the whole window. Layout stays the one of the full-size window.
//! It is for finding out whether a device is limited by fill rate (the frame
//! gets cheaper in proportion to the pixels) or by something else, and for
//! running a heavy app at a lower resolution on a weak GPU. Unset, none of
//! this does anything: [`percent`] is `None`, [`ratio`] is 1.0 and
//! [`scaled`] returns its argument.
//!
//! What the window does with it is in `android/window.rs` (buffer geometry,
//! GPUI's scale factor, touch, safe-area insets); this file only holds the
//! switch, so the parser can be tested on the host.

#![allow(unsafe_code)]

use std::sync::OnceLock;

/// The percentage asked for, 50..=100, if there is one.
///
/// Read once. 100 is kept (not folded into `None`): the window then goes
/// through the same buffer-geometry calls at its full size, a control for the
/// option.
pub fn percent() -> Option<u32> {
    static PERCENT: OnceLock<Option<u32>> = OnceLock::new();
    *PERCENT.get_or_init(|| {
        let percent = parse(&read_setting());
        if let Some(percent) = percent {
            log::info!("render_scale: rendering at {percent}% per side");
        }
        percent
    })
}

/// [`percent`] as the factor GPUI's scale factor is multiplied by, and touch
/// coordinates and insets (which arrive in the window's own pixels) are too:
/// 1.0 when the option is off.
pub fn ratio() -> f32 {
    percent().map_or(1.0, |percent| percent as f32 / 100.0)
}

/// `full` pixels of one side of the window as buffer pixels: unchanged when
/// the option is off, else rounded to the nearest pixel, at least 1.
pub fn scaled(full: i32) -> i32 {
    match percent() {
        None => full,
        Some(percent) => scale_pixels(full, percent),
    }
}

fn scale_pixels(full: i32, percent: u32) -> i32 {
    ((i64::from(full) * i64::from(percent) + 50) / 100).max(1) as i32
}

/// The percentage of a setting's text, clamped to 50..=100; `None` when it is
/// empty or not a whole number.
fn parse(text: &str) -> Option<u32> {
    text.trim()
        .trim_end_matches('%')
        .parse::<u32>()
        .ok()
        .map(|percent| percent.clamp(50, 100))
}

fn read_setting() -> String {
    if let Ok(value) = std::env::var("GPUI_RENDER_SCALE") {
        return value;
    }
    read_property()
}

#[cfg(target_os = "android")]
fn read_property() -> String {
    unsafe extern "C" {
        fn __system_property_get(name: *const i8, value: *mut i8) -> i32;
    }
    // A property value holds at most 91 characters plus the terminator.
    let mut buf = [0u8; 92];
    let n = unsafe {
        __system_property_get(
            c"debug.gpui.render_scale".as_ptr() as *const i8,
            buf.as_mut_ptr() as *mut i8,
        )
    };
    if n <= 0 {
        String::new()
    } else {
        String::from_utf8_lossy(&buf[..n as usize]).into_owned()
    }
}

#[cfg(not(target_os = "android"))]
fn read_property() -> String {
    String::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_set_means_off() {
        assert_eq!(parse(""), None);
        assert_eq!(parse("  "), None);
    }

    #[test]
    fn reads_a_percentage() {
        assert_eq!(parse("75"), Some(75));
        assert_eq!(parse(" 60 "), Some(60));
        assert_eq!(parse("50"), Some(50));
        assert_eq!(parse("100"), Some(100));
        assert_eq!(parse("80%"), Some(80));
    }

    #[test]
    fn clamps_to_50_through_100() {
        assert_eq!(parse("0"), Some(50));
        assert_eq!(parse("49"), Some(50));
        assert_eq!(parse("101"), Some(100));
        assert_eq!(parse("4000"), Some(100));
    }

    #[test]
    fn a_value_that_is_not_a_number_is_off() {
        assert_eq!(parse("abc"), None);
        assert_eq!(parse("-5"), None);
        assert_eq!(parse("7.5"), None);
        assert_eq!(parse("scale=70"), None);
    }

    #[test]
    fn scales_pixels_to_the_nearest_whole_pixel() {
        // A 720x1520 screen.
        assert_eq!(scale_pixels(720, 50), 360);
        assert_eq!(scale_pixels(1520, 50), 760);
        assert_eq!(scale_pixels(720, 75), 540);
        assert_eq!(scale_pixels(1520, 75), 1140);
        assert_eq!(scale_pixels(1080, 55), 594);
        assert_eq!(scale_pixels(1081, 55), 595);
        assert_eq!(scale_pixels(720, 100), 720);
        assert_eq!(scale_pixels(1, 50), 1);
        assert_eq!(scale_pixels(0, 50), 1);
    }

    #[test]
    fn off_by_default_on_the_host() {
        // The host has no such property and the variable is not set by the
        // test, so the option is off: nothing is scaled and GPUI's scale
        // factor is left alone.
        if std::env::var_os("GPUI_RENDER_SCALE").is_none() {
            assert_eq!(percent(), None);
            assert_eq!(ratio(), 1.0);
            assert_eq!(scaled(1520), 1520);
        }
    }
}
