//! iOS task dispatcher using Grand Central Dispatch (GCD).
//!
//! iOS shares the same GCD infrastructure as macOS, so this implementation
//! is nearly identical to the macOS dispatcher.

#![allow(non_upper_case_globals)]
#![allow(non_camel_case_types)]
#![allow(non_snake_case)]

use gpui::{PlatformDispatcher, Priority, RunnableVariant};
use std::cell::RefCell;
use std::thread;

use std::{ffi::c_void, ptr::NonNull, time::Duration};

// GCD types - these are the same on iOS and macOS
type dispatch_queue_t = *mut std::ffi::c_void;
type dispatch_time_t = u64;

const DISPATCH_TIME_NOW: dispatch_time_t = 0;
const DISPATCH_QUEUE_PRIORITY_HIGH: i64 = 2;
const DISPATCH_QUEUE_PRIORITY_DEFAULT: i64 = 0;
const DISPATCH_QUEUE_PRIORITY_LOW: i64 = -2;

// SAFETY: These are C functions from libdispatch
unsafe extern "C" {
    static _dispatch_main_q: std::ffi::c_void;
    fn dispatch_async_f(
        queue: dispatch_queue_t,
        context: *mut c_void,
        work: Option<unsafe extern "C" fn(*mut c_void)>,
    );
    fn dispatch_after_f(
        when: dispatch_time_t,
        queue: dispatch_queue_t,
        context: *mut c_void,
        work: Option<unsafe extern "C" fn(*mut c_void)>,
    );
    fn dispatch_get_global_queue(identifier: i64, flags: u64) -> dispatch_queue_t;
    fn dispatch_time(when: dispatch_time_t, delta: i64) -> dispatch_time_t;
}

pub(crate) fn dispatch_get_main_queue() -> dispatch_queue_t {
    std::ptr::addr_of!(_dispatch_main_q) as *const _ as dispatch_queue_t
}

fn priority_to_gcd(priority: Priority) -> i64 {
    match priority {
        Priority::High => DISPATCH_QUEUE_PRIORITY_HIGH,
        Priority::Low => DISPATCH_QUEUE_PRIORITY_LOW,
        _ => DISPATCH_QUEUE_PRIORITY_DEFAULT,
    }
}

thread_local! {
    /// While this is `Some`, runnables that the main thread dispatches to the
    /// main thread wait here instead of on the main queue. See
    /// [`run_with_main_thread_work`].
    static HELD: RefCell<Option<Vec<RunnableVariant>>> = const { RefCell::new(None) };
}

/// Calls `f`, then runs the main-thread work that `f` dispatched before
/// returning.
///
/// Since gpui 0.3.0, `App::open_window` opens the window from a task, so a
/// window that the launch callback opens exists only once that task has run.
/// `run_app` calls the launch callback through this function, so hosts can
/// still call `gpui_ios_get_window()` right after `gpui_ios_run_demo()`.
///
/// Only the work that `f` itself dispatches runs here. Work that it dispatches
/// in turn goes to the main queue as usual, and so does work dispatched from
/// other threads. If `f` unwinds, what it dispatched goes to the main queue.
pub(crate) fn run_with_main_thread_work(f: impl FnOnce()) {
    struct Release;
    impl Drop for Release {
        fn drop(&mut self) {
            for runnable in take_held() {
                enqueue_on_main_queue(runnable);
            }
        }
    }

    HELD.with(|held| *held.borrow_mut() = Some(Vec::new()));
    let release = Release;
    f();
    let runnables = take_held();
    drop(release);
    for runnable in runnables {
        runnable.run();
    }
}

fn take_held() -> Vec<RunnableVariant> {
    HELD.with(|held| held.borrow_mut().take())
        .unwrap_or_default()
}

/// Keeps `runnable` while [`run_with_main_thread_work`] runs on this thread,
/// and gives it back otherwise.
fn hold(runnable: RunnableVariant) -> Option<RunnableVariant> {
    let mut runnable = Some(runnable);
    let _ = HELD.try_with(|held| {
        if let Some(queue) = held.borrow_mut().as_mut() {
            queue.extend(runnable.take());
        }
    });
    runnable
}

fn enqueue_on_main_queue(runnable: RunnableVariant) {
    let context = runnable.into_raw().as_ptr() as *mut c_void;
    unsafe {
        dispatch_async_f(dispatch_get_main_queue(), context, Some(trampoline));
    }
}

pub(crate) struct IosDispatcher;

impl PlatformDispatcher for IosDispatcher {
    fn is_main_thread(&self) -> bool {
        objc2::MainThreadMarker::new().is_some()
    }

    fn dispatch(&self, runnable: RunnableVariant, priority: Priority) {
        let context = runnable.into_raw().as_ptr() as *mut c_void;
        unsafe {
            dispatch_async_f(
                dispatch_get_global_queue(priority_to_gcd(priority), 0),
                context,
                Some(trampoline),
            );
        }
    }

    fn dispatch_on_main_thread(&self, runnable: RunnableVariant, _priority: Priority) {
        if let Some(runnable) = hold(runnable) {
            enqueue_on_main_queue(runnable);
        }
    }

    fn dispatch_on_main_thread_when_idle(
        &self,
        runnable: RunnableVariant,
        _timeout: Option<Duration>,
    ) {
        // iOS has no idle-time hook, so this is plain main-queue work. It is
        // never held: work meant for idle time should not run during launch.
        enqueue_on_main_queue(runnable);
    }

    fn dispatch_after(&self, duration: Duration, runnable: RunnableVariant) {
        let context = runnable.into_raw().as_ptr() as *mut c_void;
        unsafe {
            let queue = dispatch_get_global_queue(DISPATCH_QUEUE_PRIORITY_HIGH, 0);
            let when = dispatch_time(DISPATCH_TIME_NOW, duration.as_nanos() as i64);
            dispatch_after_f(when, queue, context, Some(trampoline));
        }
    }

    fn spawn_realtime(&self, f: Box<dyn FnOnce() + Send>) {
        // On iOS, we don't have direct realtime thread control like macOS.
        // Use a high-priority GCD queue as an approximation.
        thread::Builder::new()
            .name("gpui-ios-realtime".into())
            .spawn(move || {
                f();
            })
            .ok();
    }
}

unsafe extern "C" fn trampoline(runnable: *mut c_void) {
    let task = unsafe { RunnableVariant::from_raw(NonNull::new_unchecked(runnable as *mut ())) };
    task.run();
}
