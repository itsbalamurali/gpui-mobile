//! Shared iOS utility helpers.

use objc2::runtime::AnyObject;
use objc2::{class, msg_send};

/// Create an autoreleased `NSString` from a Rust `&str`.
///
/// Uses `alloc + initWithBytes:length:encoding:` (NSUTF8StringEncoding = 4)
/// followed by `autorelease`, so callers never need to manually `release` the
/// returned pointer.
///
/// # Safety
/// Must be called from an Objective-C thread that has an active autorelease
/// pool (guaranteed by any UIKit entry-point or GCD-dispatched block).
pub unsafe fn nsstring(s: &str) -> *mut AnyObject {
    let ns: *mut AnyObject = msg_send![class!(NSString), alloc];
    let ns: *mut AnyObject = msg_send![ns,
        initWithBytes: s.as_ptr() as *const std::ffi::c_void,
        length: s.len(),
        encoding: 4u64 // NSUTF8StringEncoding
    ];
    msg_send![ns, autorelease]
}

/// Refuse a call that blocks until the main run loop completes some work.
///
/// On the main thread such a wait can never end, so `what` fails at once
/// instead of after its timeout.
#[cfg(any(feature = "file_selector", feature = "video_player"))]
pub(crate) fn ensure_off_main_thread(what: &str) -> Result<(), String> {
    if objc2::MainThreadMarker::new().is_some() {
        return Err(format!(
            "Call {what} off the main thread; it waits on the main run loop, which cannot turn while it blocks"
        ));
    }
    Ok(())
}

/// Refuse a UIKit call made off the main thread, where UIKit aborts the app.
pub(crate) fn ensure_main_thread(what: &str) -> Result<(), String> {
    if objc2::MainThreadMarker::new().is_none() {
        return Err(format!(
            "Call {what} on the main thread; UIKit is main-thread only"
        ));
    }
    Ok(())
}
