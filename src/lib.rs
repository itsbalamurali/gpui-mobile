//! GPUI Mobile Platform Support
//!
//! This crate provides mobile platform support for GPUI, enabling GPUI applications
//! to run on iOS and Android devices with native performance.
//!
//! ## Platform Architecture
//!
//! The crate mirrors the structure used by `gpui_linux`:
//! - A thin top-level `current_platform()` dispatcher that selects the right backend
//! - An `ios` module for the iOS platform (Metal renderer via `gpui_wgpu`, UIKit, CoreText)
//! - An `android` module for the Android platform (Vulkan renderer via `gpui_wgpu`, NDK)
//!
//! ## Integration with GPUI
//!
//! This crate depends on the official Zed `gpui` crate (0.3.0, from crates.io)
//! for all core types: `Platform`, `PlatformWindow`, `PlatformDisplay`,
//! `Pixels`, `DevicePixels`, `Size`, `Point`, `Bounds`, event types, text
//! system traits, etc. It also depends on `gpui_renderer_wgpu` (imported as
//! `gpui_wgpu`) for the GPU renderer (`WgpuRenderer`) and text system
//! (`CosmicTextSystem`) on both platforms.
//!
//! ## iOS
//!
//! The iOS implementation uses UIKit for windowing and `gpui_wgpu` for Metal
//! rendering.  Key modules:
//!
//! - `platform`   — `IosPlatform` implementing the GPUI `Platform` trait
//! - `window`     — `IosWindow` backed by `UIWindow` + `CAMetalLayer` + `gpui_wgpu`
//! - `display`    — `IosDisplay` wrapping `UIScreen`
//! - `dispatcher` — `IosDispatcher` using Grand Central Dispatch
//! - `events`     — Touch-to-mouse event translation
//! - `ffi`        — C-ABI bridge for Objective-C app-delegate integration
//! - `text_input` — External-keyboard HID key-code mapping
//! - `text_system`— CoreText-based text shaping (requires `font-kit` feature)
//!
//! ## Android
//!
//! The Android implementation uses the NDK for windowing and `gpui_wgpu` for
//! Vulkan rendering.  Key modules:
//!
//! - `platform`   — `AndroidPlatform` implementing the GPUI `Platform` trait
//! - `window`     — `AndroidWindow` backed by `ANativeWindow` + `gpui_wgpu`
//! - `display`    — `AndroidDisplay` wrapping NDK display info
//! - `dispatcher` — `AndroidDispatcher` using `ALooper` + thread pool
//! - `keyboard`   — Android NDK key code → GPUI `Keystroke` mapping
//! - `jni`        — `ANativeActivity_onCreate` / JNI entry points + event loop
//!
//! ## Example — iOS
//!
//! ```rust,no_run
//! # #[cfg(target_os = "ios")]
//! # {
//! use gpui_mobile::current_platform;
//! let platform = current_platform(false);
//! // Hand `platform` to GPUI's Application initialiser.
//! # }
//! ```
//!
//! ## Example — Android
//!
//! ```rust,no_run
//! # #[cfg(target_os = "android")]
//! # {
//! use gpui_mobile::current_platform;
//! let platform = current_platform(false);
//! # }
//! ```

// ── Re-export the gpui crate so consumers can access types through us ────────

pub use gpui;

// ── shared modules ───────────────────────────────────────────────────────────

pub mod components;
pub mod fingers;
#[cfg_attr(not(any(target_os = "ios", target_os = "android")), allow(dead_code))]
pub(crate) mod fling_guard;
#[cfg_attr(not(target_os = "ios"), allow(dead_code))]
pub(crate) mod frame_demand;
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) mod frame_pacer;
pub mod momentum;
pub mod packages;
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) mod pinch;
pub mod platform_view;
pub mod target_platform;
#[cfg_attr(not(target_os = "ios"), allow(dead_code))]
pub(crate) mod touch_time;

// ── System chrome (status bar / navigation bar) styling ──────────────────────

/// Controls the appearance of the device status bar text and icons.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StatusBarContentStyle {
    /// White text/icons — use on dark backgrounds.
    Light,
    /// Dark text/icons — use on light backgrounds.
    #[default]
    Dark,
}

/// Configures the system chrome (status bar and navigation bar) appearance.
///
/// Use [`set_system_chrome`] to apply a style. Colors are specified as
/// 0xRRGGBB values (no alpha). Pass `None` for a color field to leave it
/// unchanged.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SystemChromeStyle {
    /// Background color for the top safe area (behind the status bar).
    pub status_bar_color: Option<u32>,
    /// Whether the status bar content (text/icons) should be light or dark.
    pub status_bar_style: StatusBarContentStyle,
    /// Background color for the bottom safe area (behind the home indicator / nav bar).
    pub navigation_bar_color: Option<u32>,
}

impl Default for SystemChromeStyle {
    fn default() -> Self {
        Self {
            status_bar_color: None,
            status_bar_style: StatusBarContentStyle::Dark,
            navigation_bar_color: None,
        }
    }
}

/// Apply system chrome styling (status bar style, navigation bar color).
///
/// On iOS this updates `preferredStatusBarStyle` on the root view controller.
/// On Android this calls `Window.setStatusBarColor()`,
/// `Window.setNavigationBarColor()`, and configures light/dark status bar icons.
///
/// On unsupported platforms this is a no-op.
pub fn set_system_chrome(style: &SystemChromeStyle) {
    apply_system_chrome(style, None);
}

/// Apply system chrome styling with an explicit Android navigation bar icon style.
pub fn set_system_chrome_with_navigation_bar_style(
    style: &SystemChromeStyle,
    navigation_bar_style: StatusBarContentStyle,
) {
    apply_system_chrome(style, Some(navigation_bar_style));
}

fn apply_system_chrome(
    style: &SystemChromeStyle,
    navigation_bar_style: Option<StatusBarContentStyle>,
) {
    #[cfg(target_os = "ios")]
    {
        let _ = navigation_bar_style;
        ios::set_status_bar_style(style.status_bar_style);
    }
    #[cfg(target_os = "android")]
    {
        android::jni::set_system_chrome_with_navigation_bar_style(style, navigation_bar_style);
    }
    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    {
        let _ = (style, navigation_bar_style);
    }
}

// ── Text input callback ──────────────────────────────────────────────────────

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};

type TextInputCallbackFn = Box<dyn FnMut(&str)>;

/// Global flag indicating that text input was received and a re-render is needed.
///
/// GPUI only redraws when its invalidator is dirty. Since `dispatch_text_input`
/// stores text in a thread-local (`PENDING_TEXT`) outside of GPUI's entity
/// system, nothing marks the window dirty. The platform frame callbacks check
/// this flag and pass `force_render: true` to ensure the render cycle runs,
/// which in turn calls `drain_pending_text()` and updates the UI.
pub static TEXT_INPUT_DIRTY: AtomicBool = AtomicBool::new(false);

/// Marks text input as waiting and asks the platform for the frame that will
/// process it — a host that paused its frame source on an idle screen has
/// to be woken, since typing does not go through GPUI's invalidator.
pub(crate) fn mark_text_input_dirty() {
    TEXT_INPUT_DIRTY.store(true, Ordering::Release);
    #[cfg(target_os = "ios")]
    ios::ffi::wake_windows();
    #[cfg(target_os = "android")]
    android::frame_source::wake();
}

thread_local! {
    /// Global text input callback — set by the active text input component.
    /// When the software keyboard sends text, this callback is invoked.
    static TEXT_INPUT_CALLBACK: RefCell<Option<TextInputCallbackFn>> = RefCell::new(None);
}

/// Register a callback that receives text from the software keyboard.
///
/// Only one callback can be active at a time. Call with `None` to clear it.
/// This is typically called by the text input component when it gains focus.
pub fn set_text_input_callback(callback: Option<TextInputCallbackFn>) {
    TEXT_INPUT_CALLBACK.with(|cb| {
        *cb.borrow_mut() = callback;
    });
}

/// Whether a software keyboard text callback is registered. A callback that
/// is currently being invoked counts as registered.
#[cfg_attr(not(target_os = "ios"), allow(dead_code))]
pub(crate) fn has_text_input_callback() -> bool {
    TEXT_INPUT_CALLBACK.with(|cb| cb.try_borrow().map_or(true, |cb| cb.is_some()))
}

/// Dispatch text input to the registered callback.
///
/// Called internally by the platform layer when keyboard text is received.
/// Returns true if a callback handled the text. Also sets `TEXT_INPUT_DIRTY`
/// so the platform frame callback forces a re-render.
pub fn dispatch_text_input(text: &str) -> bool {
    TEXT_INPUT_CALLBACK.with(|cb| {
        if let Some(callback) = cb.borrow_mut().as_mut() {
            callback(text);
            mark_text_input_dirty();
            true
        } else {
            false
        }
    })
}

// ── Software keyboard control ────────────────────────────────────────────────

/// The type of software keyboard to present.
///
/// Maps to `UIKeyboardType` on iOS and `InputType` on Android.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum KeyboardType {
    /// Standard text keyboard.
    #[default]
    Default,
    /// Keyboard optimized for email addresses (includes @ and .).
    EmailAddress,
    /// Phone number pad.
    Phone,
    /// Numeric keypad (digits only).
    NumberPad,
    /// Keyboard optimized for URL entry.
    URL,
    /// Decimal number pad (digits and decimal point).
    Decimal,
}

/// Show the software keyboard with the default keyboard type.
///
/// On iOS this makes the hidden text input view the first responder.
/// On Android this opens the input method editor.
/// On unsupported platforms this is a no-op.
pub fn show_keyboard() {
    show_keyboard_with_type(KeyboardType::Default);
}

/// Show the software keyboard with a specific keyboard type.
///
/// On iOS this sets the keyboard type on the text input view before
/// making it first responder. On Android this opens the IME with the
/// appropriate input type.
/// On unsupported platforms this is a no-op.
pub fn show_keyboard_with_type(keyboard_type: KeyboardType) {
    #[cfg(target_os = "ios")]
    {
        if let Some(wrapper) = ios::ffi::IOS_WINDOW_LIST.get() {
            unsafe {
                let windows = &*wrapper.0.get();
                if let Some(&window) = windows.last() {
                    (*window).show_keyboard_with_type(keyboard_type);
                }
            }
        }
    }
    #[cfg(target_os = "android")]
    {
        android::jni::show_keyboard_android(keyboard_type);
    }
    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    {
        let _ = keyboard_type;
    }
}

/// Set what the focused text field asks of the soft keyboard: its layout,
/// whether the entry is secure and the action of the return key.
///
/// On iOS this configures the text input view; call it before the field takes
/// focus (GPUI then opens the keyboard itself), or while the keyboard is up to
/// change it in place. On other platforms this is a no-op.
pub fn set_keyboard_input(
    keyboard_type: KeyboardType,
    secure: bool,
    action: gpui::TextInputAction,
) {
    #[cfg(target_os = "ios")]
    {
        if let Some(wrapper) = ios::ffi::IOS_WINDOW_LIST.get() {
            unsafe {
                let windows = &*wrapper.0.get();
                if let Some(&window) = windows.last() {
                    (*window).set_keyboard_input(keyboard_type, secure, action);
                }
            }
        }
    }
    #[cfg(not(target_os = "ios"))]
    {
        let _ = (keyboard_type, secure, action);
    }
}

/// Show the soft keyboard with the traits last set by [`set_keyboard_input`],
/// where [`show_keyboard`] resets them to the default.
///
/// On iOS this makes the text input view first responder. On other platforms
/// this is [`show_keyboard`].
pub fn show_keyboard_as_configured() {
    #[cfg(target_os = "ios")]
    {
        if let Some(wrapper) = ios::ffi::IOS_WINDOW_LIST.get() {
            unsafe {
                let windows = &*wrapper.0.get();
                if let Some(&window) = windows.last() {
                    (*window).show_keyboard_as_configured();
                }
            }
        }
    }
    #[cfg(not(target_os = "ios"))]
    show_keyboard();
}

/// Hide the software keyboard.
///
/// On iOS this resigns first responder from the text input view.
/// On Android this closes the input method editor.
/// On unsupported platforms this is a no-op.
pub fn hide_keyboard() {
    #[cfg(target_os = "ios")]
    {
        if let Some(wrapper) = ios::ffi::IOS_WINDOW_LIST.get() {
            unsafe {
                let windows = &*wrapper.0.get();
                if let Some(&window) = windows.last() {
                    (*window).hide_keyboard();
                }
            }
        }
    }
    #[cfg(target_os = "android")]
    {
        android::jni::hide_keyboard_android();
    }
    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    {}
}

// ── Keyboard height ─────────────────────────────────────────────────────────

use std::sync::atomic::AtomicU32;

/// Current keyboard height in logical points, stored as `f32` bits.
///
/// Updated by the platform layer when the software keyboard shows/hides.
/// Read with `keyboard_height()`.
pub static KEYBOARD_HEIGHT_BITS: AtomicU32 = AtomicU32::new(0);

/// Get the current software keyboard height in logical points.
///
/// Returns 0.0 when the keyboard is hidden.
pub fn keyboard_height() -> f32 {
    f32::from_bits(KEYBOARD_HEIGHT_BITS.load(Ordering::Relaxed))
}

/// Set the keyboard height (called from platform layer).
pub fn set_keyboard_height(height: f32) {
    let prev = f32::from_bits(KEYBOARD_HEIGHT_BITS.load(Ordering::Relaxed));
    if (prev - height).abs() > 0.5 {
        KEYBOARD_HEIGHT_BITS.store(height.to_bits(), Ordering::Release);
        mark_text_input_dirty();
    }
}

// ── Safe area insets ─────────────────────────────────────────────────────────

/// Query the safe area insets from the platform.
///
/// Returns `(top, bottom, left, right)` in logical points.
/// On iOS this queries `safeAreaInsets` from the UIView.
/// On Android use the `AndroidWindow::safe_area_insets_logical()` method instead.
/// On unsupported platforms returns zeros.
pub fn safe_area_insets() -> (f32, f32, f32, f32) {
    #[cfg(target_os = "ios")]
    {
        if let Some(wrapper) = ios::ffi::IOS_WINDOW_LIST.get() {
            unsafe {
                let windows = &*wrapper.0.get();
                if let Some(&window) = windows.last() {
                    return (*window).safe_area_insets();
                }
            }
        }
    }
    #[cfg(not(target_os = "ios"))]
    {}
    (0.0, 0.0, 0.0, 0.0)
}

// ── platform modules ─────────────────────────────────────────────────────────

#[cfg(target_os = "ios")]
pub mod ios;

#[cfg(target_os = "android")]
pub mod android;

// ── public re-exports ────────────────────────────────────────────────────────

#[cfg(target_os = "ios")]
pub use ios::{current_platform, IosPlatform};

#[cfg(target_os = "android")]
pub use android::{current_platform, AndroidPlatform};

pub use target_platform::{target_platform, TargetPlatform, DEFAULT_PLATFORM};

// ── fallback for non-mobile host builds (e.g. documentation / CI) ────────────

/// Returns the platform implementation for the current mobile OS.
///
/// On host builds (documentation, CI) this always panics — the caller must
/// compile for `aarch64-apple-ios` or an Android target.
///
/// When compiled for iOS, returns an `Rc<dyn gpui::Platform>` backed by `IosPlatform`.
/// When compiled for Android, returns an `Rc<dyn gpui::Platform>` backed by `AndroidPlatform`.
#[cfg(not(any(target_os = "ios", target_os = "android")))]
pub fn current_platform(_headless: bool) -> ! {
    panic!(
        "gpui-mobile: `current_platform` is only available when compiled for \
         `target_os = \"ios\"` or `target_os = \"android\"`."
    );
}
