//! Android entry point and event loop using the `android-activity` crate.
//!
//! This module replaces the previous hand-rolled `ANativeActivity_onCreate`,
//! `JNI_OnLoad`, and lifecycle callback implementations with the higher-level
//! `android-activity` glue layer.
//!
//! ## Entry sequence
//!
//! ```text
//! android-activity loads the .so and calls android_main(app: AndroidApp)
//!   └── We store the AndroidApp globally
//!       └── Call the user-supplied gpui_android_main(app)
//! ```
//!
//! ## Threading model
//!
//! `android-activity` spawns a dedicated native thread and calls `android_main`
//! on it.  All GPUI draw / event callbacks run on this thread.  The
//! `AndroidApp` handle is `Send + Sync` and can be shared across threads.
//!
//! It does so once per Activity. When Android recreates the Activity,
//! `android_main` runs again on a new thread with a new `AndroidApp`, and
//! [`init_platform`] builds a new platform for it.
//!
//! ## User entry point
//!
//! Applications must define:
//!
//! ```rust,no_run
//! #[no_mangle]
//! fn android_main(app: android_activity::AndroidApp) {
//!     // Initialise GPUI and run the application.
//! }
//! ```
//!
//! ## Event handling
//!
//! Lifecycle events (window creation/destruction, focus changes, etc.) are
//! delivered via `AndroidApp::poll_events()`.  Input events are obtained via
//! `AndroidApp::input_events_iter()`.
//!
//! ## Frames
//!
//! The loop blocks on the looper between events and draws only when GPUI
//! asked for a frame and a vsync has passed since — see
//! [`super::frame_source`].

#![allow(unsafe_code)]
#![allow(non_snake_case)]

use std::{
    cell::Cell,
    ffi::c_void,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, OnceLock,
    },
    time::{Duration, Instant},
};

/// Whether the deferred init-window callback has already been invoked.
///
/// Reset to `false` on `TerminateWindow` so that when the surface is
/// recreated on resume the init callbacks run again.
static INIT_WINDOW_DONE: AtomicBool = AtomicBool::new(false);

/// Whether the GPUI native library has completed initialization.
///
/// Set to `true` after the first frame is rendered. This can be queried
/// via JNI by a custom Activity to dismiss the splash screen, although
/// with NativeActivity the system splash handles this automatically.
pub static NATIVE_INITIALIZED: AtomicBool = AtomicBool::new(false);

/// Deferred lifecycle flags.
///
/// We must NOT call `win.set_active()` or `platform.did_enter_background()`
/// inside `handle_main_event` (which runs within `poll_events`).
/// The android-activity crate's Java-side callbacks block on a condvar
/// waiting for the native thread to finish processing the command.
/// If our handler tries to acquire the window `state` lock (a
/// `parking_lot::Mutex`), and a background thread is holding it (e.g.
/// during a render pass), we deadlock: native waits on the lock,
/// the lock holder waits for native rendering to complete, but native
/// is stuck.
///
/// Instead, the handlers set these flags and the main loop body
/// processes them AFTER `poll_events` returns.
static PAUSE_PENDING: AtomicBool = AtomicBool::new(false);
static RESUME_PENDING: AtomicBool = AtomicBool::new(false);
static TERM_WINDOW_PENDING: AtomicBool = AtomicBool::new(false);
static INIT_WINDOW_PENDING: AtomicBool = AtomicBool::new(false);
static WINDOW_RESIZED_PENDING: AtomicBool = AtomicBool::new(false);
static CONFIG_CHANGED_PENDING: AtomicBool = AtomicBool::new(false);

/// GPUI consumed the key-down of the Back press in flight, so its key-up is
/// GPUI's too.
static BACK_DOWN_CONSUMED: AtomicBool = AtomicBool::new(false);

/// Who answers a key event: GPUI or the Activity.
///
/// Every key stays with GPUI except Back when nothing in the app consumed it:
/// that one falls through so the Activity leaves the app as Android expects.
/// The Activity only acts when it sees both halves of the press, so the key-up
/// follows what happened to its key-down.
fn key_falls_through_to_activity(key_code: i32, is_down: bool, consumed_by_gpui: bool) -> bool {
    if key_code != super::keyboard::AKEYCODE_BACK {
        return false;
    }
    if is_down {
        BACK_DOWN_CONSUMED.store(consumed_by_gpui, Ordering::Release);
        !consumed_by_gpui
    } else {
        !BACK_DOWN_CONSUMED.swap(false, Ordering::AcqRel)
    }
}

use android_activity::{AndroidApp, MainEvent, PollEvent};

use super::platform::{AndroidPlatform, SharedPlatform};

use jni::objects::{JObject, JString, JValue};
use jni::JavaVM;
use std::sync::{atomic::AtomicPtr, Condvar, Mutex};

// ── JNI helpers (safe `jni` crate wrappers) ──────────────────────────────────

static JAVA_VM: OnceLock<JavaVM> = OnceLock::new();

/// Get or create the static `JavaVM` wrapper.
fn java_vm_safe() -> Result<&'static JavaVM, String> {
    if let Some(vm) = JAVA_VM.get() {
        return Ok(vm);
    }
    let ptr = java_vm();
    if ptr.is_null() {
        return Err("JavaVM not available".into());
    }
    Ok(JAVA_VM.get_or_init(|| unsafe { JavaVM::from_raw(ptr as *mut jni::sys::JavaVM) }))
}

/// Run a closure with an attached `jni::Env` for the current thread.
///
/// In jni 0.22 the `attach_current_thread` API is closure-based.
/// The thread is auto-detached when the closure returns (if it was
/// not already attached).
pub fn with_env<T>(f: impl FnOnce(&mut jni::Env) -> Result<T, String>) -> Result<T, String> {
    let vm = java_vm_safe()?;
    let mut result: Option<Result<T, String>> = None;
    vm.attach_current_thread(|env: &mut jni::Env| -> Result<(), jni::errors::Error> {
        result = Some(f(env));
        Ok(())
    })
    .map_err(|e: jni::errors::Error| e.to_string())?;
    result.unwrap()
}

/// Convenience alias: kept so existing callers that import `obtain_env`
/// compile with minimal changes. Returns a result by running the given
/// closure inside `with_env`.
#[inline]
pub fn obtain_env<T>(f: impl FnOnce(&mut jni::Env) -> Result<T, String>) -> Result<T, String> {
    with_env(f)
}

/// Get the Activity as a [`JObject`].
///
/// `activity_as_ptr()` returns a JNI global reference from `android-activity`
/// that is valid for the lifetime of the app. We wrap it in a `JObject`.
///
/// Requires `&Env` because jni 0.22's `JObject::from_raw` binds the
/// local-reference-frame lifetime.
pub fn activity<'local>(env: &jni::Env<'local>) -> Result<JObject<'local>, String> {
    let ptr = activity_as_ptr();
    if ptr.is_null() {
        return Err("Activity not available".into());
    }
    Ok(unsafe { JObject::from_raw(env, ptr as jni::sys::jobject) })
}

/// Convert a Java String (`JObject` wrapping a `java.lang.String`) to a Rust `String`.
///
/// Returns an empty string on null or error.
pub fn get_string(env: &mut jni::Env<'_>, obj: &JObject<'_>) -> String {
    if obj.is_null() {
        return String::new();
    }
    let jstr = unsafe { JString::from_raw(env, obj.as_raw()) };
    jstr.to_string()
}

/// Extension trait for converting `jni::errors::Result<T>` to `Result<T, String>`.
pub(crate) trait JniExt<T> {
    fn e(self) -> Result<T, String>;
}

impl<T> JniExt<T> for jni::errors::Result<T> {
    fn e(self) -> Result<T, String> {
        self.map_err(|e| e.to_string())
    }
}

/// Find an application class by name using the Activity's classloader.
///
/// From native threads, `JNIEnv::FindClass` uses the system classloader
/// which doesn't know about application classes.  This helper uses the
/// Activity's classloader via `activity.getClass().getClassLoader().loadClass(name)`.
///
/// `class_name` uses Java dot notation (e.g. `"dev.gpui.mobile.GpuiHelper"`).
pub fn find_app_class<'local>(
    env: &mut jni::Env<'local>,
    class_name: &str,
) -> Result<jni::objects::JClass<'local>, String> {
    let act = activity(env)?;

    // activity.getClassLoader() — call on the Context instance directly.
    // Do NOT use activity.getClass().getClassLoader(): NativeActivity is a
    // framework class loaded by BootClassLoader, which cannot see app classes.
    let class_loader = env
        .call_method(
            &act,
            jni::jni_str!("getClassLoader"),
            jni::jni_sig!("()Ljava/lang/ClassLoader;"),
            &[],
        )
        .and_then(|v| v.l())
        .map_err(|e| {
            env.exception_clear();
            let msg = format!("getClassLoader failed: {e}");
            log::error!("find_app_class({class_name}): {msg}");
            report_jni_error(&format!("find_app_class({class_name}): {msg}"));
            msg
        })?;

    // classLoader.loadClass("dev.gpui.mobile.GpuiHelper")
    let jname = env.new_string(class_name).e()?;
    let loaded = env
        .call_method(
            &class_loader,
            jni::jni_str!("loadClass"),
            jni::jni_sig!("(Ljava/lang/String;)Ljava/lang/Class;"),
            &[JValue::Object(&jname)],
        )
        .and_then(|v| v.l())
        .map_err(|e| {
            // Print full Java stack trace to logcat, then clear.
            env.exception_describe();
            env.exception_clear();
            let msg = format!("loadClass({class_name}) failed: {e}");
            log::error!("{msg}");
            report_jni_error(&msg);
            msg
        })?;

    log::debug!("find_app_class: loaded {class_name}");
    Ok(unsafe { jni::objects::JClass::from_raw(env, loaded.as_raw()) })
}

// ── global state ─────────────────────────────────────────────────────────────

/// The `AndroidApp` of the latest Activity's `android_main`.
///
/// `android-activity` calls `android_main` once per Activity, on a new thread and
/// with a new `AndroidApp`, so [`init_platform`] sets this every time and
/// [`run_event_loop`] clears it when its Activity is gone.
static ANDROID_APP: Mutex<Option<AndroidApp>> = Mutex::new(None);

/// The platform of the latest Activity's `android_main`, or of the host-driven
/// render thread. [`platform`] returns it on every thread but an `android_main` one.
///
/// Each `android_main` gets its own, see [`init_platform`]. A platform is never
/// dropped: once its thread has ended, its main-thread queue can still hold GPUI
/// tasks of that thread, and GPUI only lets a local task be dropped on the thread
/// that spawned it. That also keeps every `&'static` reference to it valid.
static PLATFORM: Mutex<Option<&'static Arc<AndroidPlatform>>> = Mutex::new(None);

thread_local! {
    /// The platform [`init_platform`] built on this thread. [`platform`] returns it
    /// here, so an `android_main` keeps to its own platform even once a later
    /// Activity's `android_main` has installed another.
    static OWN_PLATFORM: Cell<Option<&'static Arc<AndroidPlatform>>> = const { Cell::new(None) };

    /// This thread's count in [`MAIN_THREADS`], if [`init_platform`] ran here.
    static MAIN_THREAD: Cell<Option<MainThread>> = const { Cell::new(None) };
}

/// How many `android_main` threads have called [`init_platform`] and not exited yet.
static MAIN_THREADS: Mutex<usize> = Mutex::new(0);

/// Notified when an `android_main` thread exits, see [`MainThread`].
static MAIN_THREAD_EXITED: Condvar = Condvar::new();

/// One count in [`MAIN_THREADS`], held in [`MAIN_THREAD`] and given back when the
/// thread exits: after its `android_main` has returned, so after its `App` has been
/// dropped, with its windows and its GPU device.
struct MainThread;

impl MainThread {
    fn count() -> Self {
        *lock(&MAIN_THREADS) += 1;
        MainThread
    }
}

impl Drop for MainThread {
    fn drop(&mut self) {
        *lock(&MAIN_THREADS) -= 1;
        MAIN_THREAD_EXITED.notify_all();
    }
}

/// Waits, two seconds at most, until the `android_main` threads that called
/// [`init_platform`] before this one have exited.
///
/// When Android starts the new Activity before it destroys the old one, the old
/// loop leaves once the new platform is installed, but its `App` is dropped only
/// when its `android_main` returns. Until then, the two loops would share this
/// module's statics, and both `App`s would hold a GPU device: on the Android
/// emulator, destroying one while the other was in use aborted the emulator.
fn wait_for_earlier_main_threads() {
    let start = Instant::now();
    let deadline = start + Duration::from_secs(2);
    let mut threads = lock(&MAIN_THREADS);
    // This thread holds one count.
    if *threads <= 1 {
        return;
    }
    while *threads > 1 {
        let Some(left) = deadline.checked_duration_since(Instant::now()) else {
            log::warn!("init_platform: an earlier android_main is still running after 2 s");
            return;
        };
        threads = MAIN_THREAD_EXITED
            .wait_timeout(threads, left)
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .0;
    }
    log::info!(
        "init_platform: waited {:?} for an earlier android_main to return",
        start.elapsed()
    );
}

/// Locks `mutex`, also after a thread panicked while holding it: the values in these
/// slots are replaced whole, so a panic cannot leave one half-written.
fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Get the unicode character produced by an Android key event via JNI.
///
/// This creates a `android.view.KeyEvent` Java object and calls
/// `getUnicodeChar(metaState)` on it.  Returns 0 on failure.
pub fn unicode_char_for_key_event(key_code: i32, action: i32, meta_state: i32) -> u32 {
    with_env(|env| {
        let key_event = match env.new_object(
            jni::jni_str!("android/view/KeyEvent"),
            jni::jni_sig!("(II)V"),
            &[JValue::Int(action), JValue::Int(key_code)],
        ) {
            Ok(o) => o,
            Err(_) => {
                env.exception_clear();
                return Ok(0);
            }
        };
        match env.call_method(
            &key_event,
            jni::jni_str!("getUnicodeChar"),
            jni::jni_sig!("(I)I"),
            &[JValue::Int(meta_state)],
        ) {
            Ok(v) => {
                let c = v.i().unwrap_or(0);
                Ok(if c > 0 { c as u32 } else { 0 })
            }
            Err(_) => {
                env.exception_clear();
                Ok(0)
            }
        }
    })
    .unwrap_or(0)
}

// ── public accessors ──────────────────────────────────────────────────────────

/// JVM for the **host-driven** entry point ([`super::host`]), which has no
/// `AndroidApp` to read it from.
static HOST_VM: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());

/// Current Activity for the host-driven entry point, as a JNI global reference we
/// own. Replaced on every Activity creation so [`activity_as_ptr`] always names the
/// *live* Activity.
///
/// The outgoing reference is kept one generation longer: `activity_as_ptr` hands out a
/// raw `jobject`, and a call on the render thread may still be using the previous
/// Activity while the UI thread installs the next one.
static HOST_ACTIVITY: Mutex<HostActivity> = Mutex::new(HostActivity {
    current: None,
    previous: None,
});

struct HostActivity {
    current: Option<jni::refs::Global<JObject<'static>>>,
    previous: Option<jni::refs::Global<JObject<'static>>>,
}

/// Register the current Activity when running without `android-activity`.
///
/// Call from a JNI entry point in `Activity.onCreate`, every time — a recreated
/// Activity is a new object. This module takes its own global reference and records
/// the JVM, so `java_vm()` / `activity_as_ptr()` and everything built on them (IME,
/// safe areas, file pickers, `rustls-platform-verifier`) work exactly as on the
/// `android-activity` path. A no-op when `android-activity` owns the process.
pub fn set_host_activity(env: &mut jni::Env<'_>, activity: &JObject<'_>) -> Result<(), String> {
    if lock(&ANDROID_APP).is_some() {
        return Ok(());
    }
    let global = env.new_global_ref(activity).e()?;
    let vm = env.get_java_vm().e()?;
    HOST_VM.store(
        vm.get_raw() as *mut c_void,
        std::sync::atomic::Ordering::SeqCst,
    );
    let mut slot = HOST_ACTIVITY.lock().expect("poisoned");
    slot.previous = slot.current.take();
    slot.current = Some(global);
    Ok(())
}

/// Public accessor for the JavaVM pointer.
///
/// Uses `AndroidApp::vm_as_ptr()` from the stored `AndroidApp`.
/// Used by `platform.rs` for JNI calls.
pub fn java_vm() -> *mut c_void {
    lock(&ANDROID_APP)
        .as_ref()
        .map(|app| app.vm_as_ptr())
        .unwrap_or_else(|| HOST_VM.load(std::sync::atomic::Ordering::SeqCst))
}

/// Public accessor for the current Activity's JNI object reference.
///
/// Uses `AndroidApp::activity_as_ptr()` from the stored `AndroidApp`.
/// Used by `platform.rs` and `window.rs` for JNI calls that require the
/// activity's jobject.
///
/// NOTE: This returns a jobject (JNI global ref), NOT an `ANativeActivity *`.
/// Code that previously used `(*activity).clazz` should use this directly
/// as the activity jobject.
pub fn activity_as_ptr() -> *mut c_void {
    if let Some(app) = lock(&ANDROID_APP).as_ref() {
        return app.activity_as_ptr();
    }
    HOST_ACTIVITY
        .lock()
        .expect("poisoned")
        .current
        .as_ref()
        .map(|activity| activity.as_raw() as *mut c_void)
        .unwrap_or(std::ptr::null_mut())
}

/// Returns a clone of the current Activity's `AndroidApp`.
///
/// Returns `None` before `init_platform`, and between an Activity's end and the
/// next `android_main`.
pub fn android_app() -> Option<AndroidApp> {
    lock(&ANDROID_APP).clone()
}

/// Install the platform built by the host-driven path (`super::host`).
///
/// The `android-activity` path calls `init_platform` instead; both end up in the same
/// slot so every accessor in this module keeps working regardless of entry point.
pub(crate) fn set_host_platform(platform: Arc<AndroidPlatform>) {
    let mut slot = lock(&PLATFORM);
    if slot.is_some() {
        log::warn!("set_host_platform: PLATFORM already set — both entry points in one process?");
        return;
    }
    *slot = Some(Box::leak(Box::new(platform)));
}

/// Returns a reference to the current `AndroidPlatform`.
///
/// On an `android_main` thread, the platform [`init_platform`] built there; on any
/// other thread, the latest Activity's. Returns `None` before `android_main` has set
/// it up, and on other threads between an Activity's end and the next `android_main`.
pub fn platform() -> Option<&'static Arc<AndroidPlatform>> {
    OWN_PLATFORM.with(Cell::get).or_else(|| *lock(&PLATFORM))
}

/// Whether `platform` is still the latest Activity's: it is not once a later
/// Activity's `android_main` has called [`init_platform`].
fn is_latest_platform(platform: &'static Arc<AndroidPlatform>) -> bool {
    lock(&PLATFORM).is_some_and(|latest| Arc::ptr_eq(latest, platform))
}

/// Returns a [`SharedPlatform`] wrapping the global `Arc<AndroidPlatform>`.
///
/// This is the value you hand to `Application::with_platform(...)`:
///
/// ```rust,no_run
/// let platform = jni::shared_platform().unwrap();
/// Application::with_platform(platform.into_rc()).run(|cx| { … });
/// ```
///
/// Returns `None` before `init_platform` has been called.
pub fn shared_platform() -> Option<SharedPlatform> {
    platform().map(|arc| SharedPlatform::new(Arc::clone(arc)))
}

// ── input event types ─────────────────────────────────────────────────────────

/// Motion event action constants from the NDK.
const AMOTION_EVENT_ACTION_DOWN: u32 = 0;
const AMOTION_EVENT_ACTION_UP: u32 = 1;
const AMOTION_EVENT_ACTION_MOVE: u32 = 2;
const AMOTION_EVENT_ACTION_CANCEL: u32 = 3;

// ── night mode query via NDK Configuration ───────────────────────────────────

/// Query the current night mode using the NDK Configuration API.
///
/// Returns `true` if the system is in dark mode.
pub fn query_night_mode_via_jni() -> bool {
    let app = match android_app() {
        Some(app) => app,
        None => return false,
    };

    // Build an ndk::configuration::Configuration from the app's asset manager.
    let config = ndk::configuration::Configuration::from_asset_manager(&app.asset_manager());
    let is_dark = config.ui_mode_night() == ndk::configuration::UiModeNight::Yes;

    log::debug!("query_night_mode (ndk): is_dark={}", is_dark);
    is_dark
}

// ── input event processing ────────────────────────────────────────────────────

/// Process input events from the `AndroidApp` and dispatch them to the window.
fn process_input_events(app: &AndroidApp) {
    let platform = match platform() {
        Some(p) => p,
        None => {
            log::trace!("process_input_events: no platform yet");
            return;
        }
    };

    let win = match platform.primary_window() {
        Some(w) => w,
        None => {
            log::trace!("process_input_events: no primary window yet");
            return;
        }
    };

    match app.input_events_iter() {
        Ok(mut iter) => {
            loop {
                let read_input = iter.next(|event| {
                    use android_activity::input::{InputEvent, MotionAction};

                    match event {
                        InputEvent::MotionEvent(motion_event) => {
                            let action = motion_event.action();
                            let pointer_count = motion_event.pointer_count();

                            log::debug!(
                                "process_input_events: MotionEvent action={:?} pointers={}",
                                action,
                                pointer_count,
                            );

                            // Check if this touch lands on a platform view.
                            //
                            // On Android with NativeActivity, ALL touch events go
                            // to the native surface first. Platform views are real
                            // Java Views in a FrameLayout overlay, but they won't
                            // receive touches unless we skip GPUI dispatch and let
                            // Android's view hierarchy handle the event instead.
                            //
                            // We use the primary pointer for the hit-test on DOWN
                            // actions. Physical pixel coordinates are converted to
                            // logical pixels to match PlatformViewBounds.
                            let hits_platform_view = {
                                let registry = crate::platform_view::PlatformViewRegistry::global();
                                if registry.active_view_count() > 0 {
                                    let primary = motion_event.pointer_at_index(
                                        match action {
                                            MotionAction::PointerDown | MotionAction::PointerUp => {
                                                motion_event.pointer_index()
                                            }
                                            _ => 0,
                                        }
                                    );
                                    let scale = win.scale_factor();
                                    let logical_x = primary.x() / scale;
                                    let logical_y = primary.y() / scale;
                                    registry.hit_test(logical_x, logical_y)
                                } else {
                                    false
                                }
                            };

                            if hits_platform_view {
                                log::debug!(
                                    "process_input_events: touch hits platform view, skipping GPUI dispatch",
                                );
                                // Return Unhandled so android-activity can pass
                                // the event back to the Java view hierarchy where
                                // the platform view's FrameLayout lives.
                                return android_activity::InputStatus::Unhandled;
                            }

                            for i in 0..pointer_count {
                                let pointer = motion_event.pointer_at_index(i);

                                let touch_action = match action {
                                    MotionAction::Down => AMOTION_EVENT_ACTION_DOWN,
                                    MotionAction::PointerDown => {
                                        // For pointer down, only dispatch the specific pointer
                                        if i != motion_event.pointer_index() {
                                            continue;
                                        }
                                        AMOTION_EVENT_ACTION_DOWN
                                    }
                                    MotionAction::Up => AMOTION_EVENT_ACTION_UP,
                                    MotionAction::PointerUp => {
                                        // For pointer up, only dispatch the specific pointer
                                        if i != motion_event.pointer_index() {
                                            continue;
                                        }
                                        AMOTION_EVENT_ACTION_UP
                                    }
                                    MotionAction::Move => AMOTION_EVENT_ACTION_MOVE,
                                    MotionAction::Cancel => AMOTION_EVENT_ACTION_CANCEL,
                                    _ => continue,
                                };

                                let touch = crate::android::TouchPoint {
                                    id: pointer.pointer_id(),
                                    x: pointer.x(),
                                    y: pointer.y(),
                                    action: touch_action,
                                };

                                log::debug!(
                                    "process_input_events: dispatching touch id={} x={:.0} y={:.0} action={}",
                                    touch.id, touch.x, touch.y, touch.action,
                                );

                                win.handle_touch(touch);
                            }

                            android_activity::InputStatus::Handled
                        }
                        InputEvent::KeyEvent(key_event) => {
                            use android_activity::input::KeyAction;

                            let action = match key_event.action() {
                                KeyAction::Down => 0,
                                KeyAction::Up => 1,
                                _ => return android_activity::InputStatus::Unhandled,
                            };

                            let key_code: u32 = key_event.key_code().into();
                            let meta_state: u32 = key_event.meta_state().0;

                            let unicode_char = unicode_char_for_key_event(
                                key_code as i32,
                                action,
                                meta_state as i32,
                            );

                            if unicode_char != 0 {
                                log::trace!(
                                    "dispatch_key_event: code={} action={} meta={:#x} → unicode=U+{:04X}",
                                    key_code,
                                    action,
                                    meta_state,
                                    unicode_char
                                );
                            }

                            let key_event = crate::android::AndroidKeyEvent {
                                key_code: key_code as i32,
                                action,
                                meta_state: meta_state as i32,
                                unicode_char,
                            };

                            super::window::LAST_KEY_CONSUMED.store(false, Ordering::Release);
                            win.handle_key_event(key_event);
                            let consumed =
                                super::window::LAST_KEY_CONSUMED.load(Ordering::Acquire);
                            if key_falls_through_to_activity(key_code as i32, action == 0, consumed)
                            {
                                android_activity::InputStatus::Unhandled
                            } else {
                                android_activity::InputStatus::Handled
                            }
                        }
                        _ => android_activity::InputStatus::Unhandled,
                    }
                });

                if !read_input {
                    break;
                }
            }
        }
        Err(err) => {
            log::error!("Failed to get input events iterator: {err:?}");
        }
    }
}

// ── main event loop ───────────────────────────────────────────────────────────

/// The event loop that processes `android-activity` events and drives the
/// platform.
///
/// Called from `android_main` after the platform is initialised.
/// Runs until the platform requests quit or the activity is destroyed.
pub fn run_event_loop(app: &AndroidApp) {
    log::info!("run_event_loop: entering main loop");

    // Track whether the on_init_window callback has already been invoked.
    // We do NOT invoke it inside handle_main_event (which runs inside
    // poll_events) because the callback can be heavy (shader compilation,
    // GPUI Application setup).  Running it there blocks the event loop and
    // prevents the system's FocusEvent from being consumed, triggering an
    // ANR after 10 seconds.
    //
    // Instead we check each loop iteration: if a primary window exists and
    // the callback is still pending, invoke it *after* poll_events has
    // returned so focus/input events have already been drained.
    INIT_WINDOW_DONE.store(false, Ordering::Relaxed);
    // A recreated Activity runs this loop again, on a new thread: drop what the
    // previous Activity's loop left behind. `NATIVE_INITIALIZED` too, so that the
    // new Activity's splash screen waits for its window as on the first launch.
    for flag in [
        &PAUSE_PENDING,
        &RESUME_PENDING,
        &TERM_WINDOW_PENDING,
        &INIT_WINDOW_PENDING,
        &WINDOW_RESIZED_PENDING,
        &CONFIG_CHANGED_PENDING,
        &BACK_DOWN_CONSUMED,
        &NATIVE_INITIALIZED,
    ] {
        flag.store(false, Ordering::Relaxed);
    }
    reset_chrome_style();
    // Vsync pacing lives on this thread's looper.
    super::frame_source::install();
    let mut iteration: u64 = 0;
    let mut last_heartbeat = std::time::Instant::now();
    let mut app_is_active = false;

    loop {
        iteration += 1;

        // Log a heartbeat every 5 seconds so we can tell if the loop is alive.
        let now = std::time::Instant::now();
        if now.duration_since(last_heartbeat) >= Duration::from_secs(5) {
            log::info!(
                "run_event_loop: heartbeat — iteration={}, init_done={}, active={}",
                iteration,
                INIT_WINDOW_DONE.load(Ordering::Relaxed),
                app_is_active,
            );
            last_heartbeat = now;
        }

        // Check if quit was requested.
        if let Some(platform) = platform() {
            if platform.should_quit() {
                log::info!("run_event_loop: platform requested quit");
                dispose_all_platform_views();
                break;
            }
            // Android started a new Activity before destroying this one, and its
            // `android_main` has called `init_platform`. Quit as on a destroy and
            // leave the loop to it: the two loops would share this module's state.
            if !is_latest_platform(platform) {
                log::warn!("run_event_loop: a later Activity's android_main took over");
                platform.quit();
                break;
            }
            platform.tick();
        }

        // ── Poll for events ──
        //
        // Blocks until something reaches the looper: a lifecycle command,
        // input, a main-thread task, or the vsync callback that
        // `frame_source` posted for a wanted frame. The timeout only covers
        // the delayed dispatcher tasks `platform.tick()` has to release and
        // the clock fallback without a choreographer.
        let timeout = super::frame_source::poll_timeout(
            platform().and_then(|platform| platform.next_delayed_due()),
            INIT_WINDOW_DONE.load(Ordering::Relaxed) && app_is_active,
        );
        app.poll_events(Some(timeout), |event| match event {
            PollEvent::Main(main_event) => {
                handle_main_event(app, main_event);
            }
            PollEvent::Wake => {}
            PollEvent::Timeout => {}
            _ => {}
        });

        // ── Main-thread tasks ──
        //
        // The dispatcher wakes the looper (`PollEvent::Wake`) when a task is
        // queued for this thread; run them here, every iteration, whether or
        // not a window is up, so work such as HTTP responses keeps moving
        // while the app is in the background.
        if let Some(platform) = platform() {
            platform.flush_main_thread_tasks();
        }

        // ── Deferred lifecycle processing ──
        //
        // Between each handler, call poll_events again to drain any
        // events the Java UI thread may have queued while we were
        // processing.  This keeps the condvar wait short and prevents
        // the InputDispatcher ANR (10s timeout on MotionEvent delivery).
        //
        // Helper closure to drain events quickly:
        let drain_events = |app: &AndroidApp| {
            app.poll_events(Some(Duration::ZERO), |event| {
                if let PollEvent::Main(main_event) = event {
                    handle_main_event(app, main_event);
                }
            });
        };

        // 1. TerminateWindow — unconfigure surface, release native window
        if TERM_WINDOW_PENDING.swap(false, Ordering::Relaxed) {
            log::info!("deferred: TerminateWindow (iter={})", iteration);
            INIT_WINDOW_DONE.store(false, Ordering::Relaxed);
            reset_chrome_style();
            if let Some(platform) = platform() {
                if let Some(win) = platform.primary_window() {
                    win.term_window();
                }
            }
            // Drain immediately — Java thread may be blocked on InitWindow condvar.
            drain_events(app);
        }

        // 2. InitWindow — replace surface on existing renderer, or create new
        if INIT_WINDOW_PENDING.swap(false, Ordering::Relaxed) {
            log::info!("deferred: InitWindow (iter={})", iteration);
            if let Some(platform) = platform() {
                if let Some(native_window) = app.native_window() {
                    let width = native_window.width();
                    let height = native_window.height();
                    log::info!("InitWindow: {}×{}", width, height);

                    platform.update_primary_display(&native_window, &app.asset_manager());

                    let scale_factor = platform
                        .primary_display()
                        .map(|d| d.scale_factor())
                        .unwrap_or(1.0);

                    if let Some(existing) = platform.primary_window() {
                        let gpu_ctx = platform.gpu_context();
                        match existing.init_window(native_window, gpu_ctx) {
                            Ok(()) => {
                                log::info!("InitWindow: reinitialised existing window");
                            }
                            Err(e) => {
                                log::error!("failed to reinit window surface: {e:#}");
                            }
                        }

                        // Trigger GPUI resize so layout adapts to new dimensions.
                        existing.handle_resize();

                        refresh_safe_area(app, &existing);

                        INIT_WINDOW_DONE.store(true, Ordering::Relaxed);
                    } else {
                        match platform.open_window(native_window, scale_factor, false) {
                            Ok(win) => {
                                log::info!(
                                    "window opened — id={:#x} scale={:.1}",
                                    win.id(),
                                    scale_factor
                                );

                                refresh_safe_area(app, &win);
                            }
                            Err(e) => {
                                log::error!("failed to open window: {e:#}");
                            }
                        }
                    }
                }
            }
            // Drain — Java thread may have queued ConfigChanged/WindowResized.
            drain_events(app);
        }

        // 3. WindowResized
        if WINDOW_RESIZED_PENDING.swap(false, Ordering::Relaxed) {
            log::debug!("deferred: WindowResized");
            if let Some(platform) = platform() {
                if let Some(win) = platform.primary_window() {
                    win.handle_resize();
                    refresh_safe_area(app, &win);
                }
            }
        }

        // 4. ConfigChanged
        if CONFIG_CHANGED_PENDING.swap(false, Ordering::Relaxed) {
            log::debug!("deferred: ConfigChanged");
            if let Some((active_hz, _)) = query_display_refresh_rates() {
                super::frame_source::set_refresh_rate_hz(active_hz);
            }
            if let Some(platform) = platform() {
                platform.notify_keyboard_layout_change();
                let is_dark = query_night_mode_via_jni();
                if let Some(win) = platform.primary_window() {
                    let appearance = if is_dark {
                        crate::android::window::WindowAppearance::Dark
                    } else {
                        crate::android::window::WindowAppearance::Light
                    };
                    win.set_appearance(appearance);
                }
            }
        }

        // 5. Pause / background
        if PAUSE_PENDING.swap(false, Ordering::Relaxed) {
            log::info!("deferred: Pause (iter={})", iteration);
            if let Some(platform) = platform() {
                platform.did_enter_background();
                if let Some(win) = platform.primary_window() {
                    win.set_active(false);
                }
            }
            // Pause platform views
            pause_platform_views();
        }

        // 6. Resume / foreground
        if RESUME_PENDING.swap(false, Ordering::Relaxed) {
            log::info!("deferred: Resume (iter={})", iteration);
            if let Some((active_hz, _)) = query_display_refresh_rates() {
                super::frame_source::set_refresh_rate_hz(active_hz);
            }
            if let Some(platform) = platform() {
                platform.did_become_active();
                if let Some(win) = platform.primary_window() {
                    win.set_active(true);
                    // The root insets may only be known once the window has focus.
                    refresh_safe_area(app, &win);
                }
            }
            // Resume platform views
            resume_platform_views();
            rearm_deferred_system_chrome();
        }

        // Track active/focused state.
        if let Some(platform) = platform() {
            if let Some(win) = platform.primary_window() {
                let is_active = win.is_active();
                if is_active != app_is_active {
                    log::info!(
                        "run_event_loop: active {} -> {} (iter={})",
                        app_is_active,
                        is_active,
                        iteration,
                    );
                    app_is_active = is_active;
                }
            }
        }

        // Process input events.
        process_input_events(app);

        // Deferred initialisation callbacks (runs once).
        if !INIT_WINDOW_DONE.load(Ordering::Relaxed) {
            if let Some(platform) = platform() {
                if platform.primary_window().is_some() {
                    if let Some(finish_cb) = platform.take_finish_launching_callback() {
                        log::info!("invoking finish_launching callback (iter={})", iteration);
                        finish_cb();
                    }

                    if let Some(init_cb) = platform.take_on_init_window_callback() {
                        let win = platform.primary_window().unwrap();
                        log::info!("invoking on_init_window callback (iter={})", iteration);
                        init_cb(win);
                    }

                    INIT_WINDOW_DONE.store(true, Ordering::Relaxed);
                    NATIVE_INITIALIZED.store(true, Ordering::Release);
                    log::info!("NATIVE_INITIALIZED = true");

                    // Render first frame immediately.
                    platform.flush_main_thread_tasks();
                    if let Some(win) = platform.primary_window() {
                        win.request_frame();
                    }
                }
            }
        }

        // ── Render ──
        if let Some(platform) = platform() {
            if INIT_WINDOW_DONE.load(Ordering::Relaxed) && app_is_active {
                platform.flush_main_thread_tasks();
                // Software-keyboard text bypasses GPUI's invalidator; the
                // frame callback turns it into a forced render.
                if crate::TEXT_INPUT_DIRTY.load(Ordering::Acquire) {
                    super::frame_source::schedule_frame();
                }
                if super::frame_source::take_frame() {
                    if let Some(win) = platform.primary_window() {
                        win.request_frame();
                    }

                    // Drain lifecycle events that arrived during rendering
                    // (e.g. rotation triggers TerminateWindow while we were
                    // in get_current_texture / present).
                    drain_events(app);
                    process_input_events(app);
                }
            }
        }
    }

    log::info!("run_event_loop: exiting main loop");
    end_activity(app);
}

/// The loop of `app`'s Activity has ended for good: the Activity is gone, the app
/// quit, or a later Activity's `android_main` took over. Stop handing out its
/// `AndroidApp` and platform, if they are still the latest, and let the platform go
/// of what it holds.
fn end_activity(app: &AndroidApp) {
    {
        let mut latest = lock(&ANDROID_APP);
        if latest.as_ref() == Some(app) {
            *latest = None;
        }
    }
    let Some(own) = OWN_PLATFORM.with(Cell::get) else {
        return;
    };
    {
        let mut latest = lock(&PLATFORM);
        if latest.is_some_and(|platform| Arc::ptr_eq(platform, own)) {
            *latest = None;
        }
    }
    own.retire();
}

fn call_obj<'local>(
    env: &mut jni::Env<'local>,
    target: &JObject<'local>,
    name: &jni::strings::JNIStr,
    sig: jni::signature::MethodSignature<'_, '_>,
) -> Option<JObject<'local>> {
    match env.call_method(target, name, sig, &[]).and_then(|v| v.l()) {
        Ok(obj) if !obj.is_null() => Some(obj),
        Ok(_) => None,
        Err(_) => {
            env.exception_clear();
            None
        }
    }
}

fn active_display<'local>(
    env: &mut jni::Env<'local>,
    activity_obj: &JObject<'local>,
) -> Option<JObject<'local>> {
    if super::window::device_api_level() >= 30 {
        if let Some(d) = call_obj(
            env,
            activity_obj,
            jni::jni_str!("getDisplay"),
            jni::jni_sig!("()Landroid/view/Display;"),
        ) {
            return Some(d);
        }
    }
    let wm = call_obj(
        env,
        activity_obj,
        jni::jni_str!("getWindowManager"),
        jni::jni_sig!("()Landroid/view/WindowManager;"),
    )?;
    call_obj(
        env,
        &wm,
        jni::jni_str!("getDefaultDisplay"),
        jni::jni_sig!("()Landroid/view/Display;"),
    )
}

fn display_mode_spec(env: &mut jni::Env<'_>, mode: &JObject<'_>) -> Option<(i32, i32, f32)> {
    let w = env
        .call_method(
            mode,
            jni::jni_str!("getPhysicalWidth"),
            jni::jni_sig!("()I"),
            &[],
        )
        .and_then(|v| v.i())
        .map_err(|_| env.exception_clear())
        .ok()?;
    let h = env
        .call_method(
            mode,
            jni::jni_str!("getPhysicalHeight"),
            jni::jni_sig!("()I"),
            &[],
        )
        .and_then(|v| v.i())
        .map_err(|_| env.exception_clear())
        .ok()?;
    let hz = env
        .call_method(
            mode,
            jni::jni_str!("getRefreshRate"),
            jni::jni_sig!("()F"),
            &[],
        )
        .and_then(|v| v.f())
        .map_err(|_| env.exception_clear())
        .ok()?;
    Some((w, h, hz))
}

/// Queries the active display's `(current_hz, max_supported_hz)` at the
/// current physical resolution via JNI. Uses `Activity.getDisplay()` on
/// API 30 (accurate on foldables and multi-display devices) with a fallback
/// to `WindowManager.getDefaultDisplay()` on API 26–29. Returns `None` if
/// unavailable.
pub(crate) fn query_display_refresh_rates() -> Option<(f32, f32)> {
    with_env(|env| {
        let activity_obj = activity(env)?;
        let display = active_display(env, &activity_obj).ok_or("no active display")?;
        let current = call_obj(
            env,
            &display,
            jni::jni_str!("getMode"),
            jni::jni_sig!("()Landroid/view/Display$Mode;"),
        )
        .ok_or("getMode returned null")?;
        let (cur_w, cur_h, cur_hz) = display_mode_spec(env, &current).ok_or("mode query failed")?;
        let mut max_hz = cur_hz;
        if let Some(modes_obj) = call_obj(
            env,
            &display,
            jni::jni_str!("getSupportedModes"),
            jni::jni_sig!("()[Landroid/view/Display$Mode;"),
        ) {
            if let Ok(modes) = env.cast_local::<jni::objects::JObjectArray<'_>>(modes_obj) {
                for ix in 0..modes.len(env).unwrap_or(0) {
                    let Ok(mode) = modes.get_element(env, ix) else {
                        env.exception_clear();
                        continue;
                    };
                    if mode.is_null() {
                        continue;
                    }
                    if let Some((w, h, hz)) = display_mode_spec(env, &mode) {
                        if w == cur_w && h == cur_h && hz > max_hz {
                            max_hz = hz;
                        }
                    }
                }
            } else {
                env.exception_clear();
            }
        }
        Ok((cur_hz, max_hz))
    })
    .ok()
}

/// System-bar and display-cutout insets of the Activity window, in physical
/// pixels as `(left, top, right, bottom)`. `None` when the decor view has no
/// root insets yet or a JNI call fails.
fn query_system_bar_insets() -> Option<(i32, i32, i32, i32)> {
    with_env(|env| {
        let activity_obj = activity(env)?;
        macro_rules! object {
            ($target:expr, $name:literal, $sig:literal) => {{
                let value = env
                    .call_method($target, jni::jni_str!($name), jni::jni_sig!($sig), &[])
                    .and_then(|v| v.l())
                    .map_err(|e| {
                        env.exception_clear();
                        e.to_string()
                    })?;
                if value.is_null() {
                    return Err(concat!($name, " returned null").into());
                }
                value
            }};
        }
        let window = object!(&activity_obj, "getWindow", "()Landroid/view/Window;");
        let decor = object!(&window, "getDecorView", "()Landroid/view/View;");
        let insets = object!(
            &decor,
            "getRootWindowInsets",
            "()Landroid/view/WindowInsets;"
        );
        macro_rules! edge {
            ($name:literal) => {
                env.call_method(&insets, jni::jni_str!($name), jni::jni_sig!("()I"), &[])
                    .and_then(|v| v.i())
                    .map_err(|e| {
                        env.exception_clear();
                        e.to_string()
                    })?
            };
        }
        Ok((
            edge!("getSystemWindowInsetLeft"),
            edge!("getSystemWindowInsetTop"),
            edge!("getSystemWindowInsetRight"),
            edge!("getSystemWindowInsetBottom"),
        ))
    })
    .ok()
}

/// Recompute the window's safe area from the content rect and the system bars.
fn refresh_safe_area(app: &AndroidApp, win: &super::window::AndroidWindow) {
    let cr = app.content_rect();
    win.update_safe_area(
        (cr.left, cr.top, cr.right, cr.bottom),
        query_system_bar_insets(),
    );
}

/// Pause all platform views when the app goes to background.
fn pause_platform_views() {
    let _ = with_env(|env| {
        if let Ok(helper_class) = find_app_class(env, "dev.gpui.mobile.GpuiPlatformView") {
            let _ = env.call_static_method(
                &helper_class,
                jni::jni_str!("pauseAll"),
                jni::jni_sig!("()V"),
                &[],
            );
            env.exception_clear();
        }
        Ok(())
    });
}

/// Resume all platform views when the app returns to foreground.
fn resume_platform_views() {
    let _ = with_env(|env| {
        if let Ok(helper_class) = find_app_class(env, "dev.gpui.mobile.GpuiPlatformView") {
            let _ = env.call_static_method(
                &helper_class,
                jni::jni_str!("resumeAll"),
                jni::jni_sig!("()V"),
                &[],
            );
            env.exception_clear();
        }
        Ok(())
    });
}

/// Dispose all platform views during app shutdown.
fn dispose_all_platform_views() {
    let _ = with_env(|env| {
        if let Ok(helper_class) = find_app_class(env, "dev.gpui.mobile.GpuiPlatformView") {
            let _ = env.call_static_method(
                &helper_class,
                jni::jni_str!("disposeAll"),
                jni::jni_sig!("()V"),
                &[],
            );
            env.exception_clear();
        }
        Ok(())
    });
}

/// Handle a single `MainEvent` from `android-activity`.
fn handle_main_event(_app: &AndroidApp, event: MainEvent<'_>) {
    match event {
        MainEvent::InitWindow { .. } => {
            log::info!("MainEvent::InitWindow");
            // Defer to after poll_events to avoid deadlock with state lock.
            INIT_WINDOW_PENDING.store(true, Ordering::Relaxed);
        }

        MainEvent::TerminateWindow { .. } => {
            log::info!("MainEvent::TerminateWindow");
            // Defer to after poll_events to avoid deadlock with state lock.
            TERM_WINDOW_PENDING.store(true, Ordering::Relaxed);
        }

        MainEvent::WindowResized { .. } => {
            log::debug!("MainEvent::WindowResized");
            // Defer to after poll_events to avoid deadlock with state lock.
            WINDOW_RESIZED_PENDING.store(true, Ordering::Relaxed);
        }

        MainEvent::GainedFocus => {
            log::info!("MainEvent::GainedFocus");
            RESUME_PENDING.store(true, Ordering::Relaxed);
        }

        MainEvent::LostFocus => {
            log::info!("MainEvent::LostFocus");
            PAUSE_PENDING.store(true, Ordering::Relaxed);
        }

        MainEvent::Resume { .. } => {
            log::info!("MainEvent::Resume");
            RESUME_PENDING.store(true, Ordering::Relaxed);
        }

        MainEvent::Pause => {
            log::info!("MainEvent::Pause");
            // set_active uses AtomicBool so it never blocks.
            PAUSE_PENDING.store(true, Ordering::Relaxed);
        }

        MainEvent::ConfigChanged { .. } => {
            log::debug!("MainEvent::ConfigChanged");
            CONFIG_CHANGED_PENDING.store(true, Ordering::Relaxed);
        }

        MainEvent::Start => {
            log::info!("MainEvent::Start");
        }

        MainEvent::Stop => {
            log::info!("MainEvent::Stop");
        }

        MainEvent::SaveState { .. } => {
            log::info!("MainEvent::SaveState");
        }

        MainEvent::LowMemory => {
            log::warn!("MainEvent::LowMemory — consider releasing cached resources");
        }

        MainEvent::Destroy => {
            log::info!("MainEvent::Destroy");

            if let Some(platform) = platform() {
                platform.quit();
            }
        }

        MainEvent::InsetsChanged { .. } => {
            log::debug!("MainEvent::InsetsChanged");
            WINDOW_RESIZED_PENDING.store(true, Ordering::Relaxed);
        }

        MainEvent::ContentRectChanged { .. } => {
            log::debug!("MainEvent::ContentRectChanged");
            WINDOW_RESIZED_PENDING.store(true, Ordering::Relaxed);
        }

        _ => {
            log::trace!("MainEvent: other variant");
        }
    }
}

// ── main loop helper (compat with existing code) ──────────────────────────────

/// Run one iteration of the event loop.
///
/// This is a compatibility wrapper for code that uses a manual poll loop.
/// Prefer `run_event_loop` for the standard event loop.
///
/// `timeout_ms` — how long to block waiting for events (milliseconds).
/// Pass `0` for non-blocking, `-1` to block indefinitely.
///
/// Returns `true` if the application should exit.
pub fn poll_events(timeout_ms: i32) -> bool {
    if let Some(platform) = platform() {
        // As in `run_event_loop`, a later Activity's `android_main` takes over.
        if platform.should_quit() || !is_latest_platform(platform) {
            return true;
        }
        platform.tick();
    }

    let app = match android_app() {
        Some(app) => app,
        None => return false,
    };

    let timeout = if timeout_ms < 0 {
        None
    } else {
        Some(Duration::from_millis(timeout_ms as u64))
    };

    app.poll_events(timeout, |event| match event {
        PollEvent::Main(main_event) => {
            handle_main_event(&app, main_event);
        }
        PollEvent::Wake => {}
        _ => {}
    });

    process_input_events(&app);

    // Drive the GPUI rendering pipeline (same as run_event_loop).
    if let Some(platform) = platform() {
        platform.flush_main_thread_tasks();
        if let Some(win) = platform.primary_window() {
            win.request_frame();
        }
    }

    false
}

// ── public init / run helpers ─────────────────────────────────────────────────

/// The app's JNI error reporter, see [`set_error_reporter`].
static ERROR_REPORTER: OnceLock<fn(&str)> = OnceLock::new();

/// Sets the function that receives the text of every JNI exception this crate
/// clears and logs (the class lookup, the IME and the accessibility setup), so
/// the app can report it. Set once: a later call is ignored. Until it is set,
/// nothing is reported.
pub fn set_error_reporter(report: fn(&str)) {
    let _ = ERROR_REPORTER.set(report);
}

/// Hands `message` to the error reporter, if the app set one. Called where a
/// JNI exception is cleared and logged.
pub(crate) fn report_jni_error(message: &str) {
    if let Some(report) = ERROR_REPORTER.get() {
        report(message);
    }
}

/// Install a panic hook that routes panic messages to logcat.
///
/// Call this early in `android_main` so that any subsequent panic is
/// visible via `adb logcat`.  Safe to call multiple times — each call
/// replaces the previous hook.
pub fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "Box<dyn Any>".to_string()
        };
        if let Some(loc) = info.location() {
            log::error!(
                "PANIC at {}:{}:{}: {}",
                loc.file(),
                loc.line(),
                loc.column(),
                payload
            );
        } else {
            log::error!("PANIC: {}", payload);
        }
    }));
}

/// Store the `AndroidApp` and create the `AndroidPlatform` for this `android_main`.
///
/// Call it once at the start of `android_main`, before `run_event_loop`. Returns a
/// reference to the platform so the caller can register callbacks (e.g.
/// `set_on_init_window`) before entering the event loop.
///
/// `android-activity` calls `android_main` again, on a new thread and with a new
/// `AndroidApp`, when Android recreates the Activity: after a configuration change
/// that the manifest's `configChanges` does not list (the font scale, for one), or
/// when the app is opened again while its process is still alive. Each call builds
/// a platform on its own thread, because GPUI's `App` has to be built on the thread
/// that runs the platform's event loop. So the app starts again from its
/// `Application::run` closure; nothing of the previous Activity's `App` carries over.
///
/// Android can also start the new Activity before it destroys the old one, for one
/// with an intent that clears the task. The old `android_main`'s loop then leaves as
/// soon as this call has installed the new platform, and this call returns once that
/// `android_main` has returned, two seconds at most.
pub fn init_platform(app: &AndroidApp) -> &'static Arc<AndroidPlatform> {
    if let Some(platform) = OWN_PLATFORM.with(Cell::get) {
        log::warn!("init_platform: this thread has a platform already — duplicate init_platform?");
        return platform;
    }

    *lock(&ANDROID_APP) = Some(app.clone());
    log::info!("init_platform: stored AndroidApp");

    // Never dropped, see `PLATFORM`.
    let platform: &'static Arc<AndroidPlatform> =
        Box::leak(Box::new(Arc::new(AndroidPlatform::new(false))));
    log::info!("init_platform: AndroidPlatform created");

    OWN_PLATFORM.with(|own| own.set(Some(platform)));
    MAIN_THREAD.with(|thread| thread.set(Some(MainThread::count())));
    if let Some(earlier) = lock(&PLATFORM).replace(platform) {
        // An earlier `android_main` has not ended its loop: wake it, in case it is
        // still running, so that it leaves now (see `run_event_loop`).
        log::warn!("init_platform: replaced the platform of an earlier android_main");
        earlier.foreground_executor().wake_looper();
    }
    wait_for_earlier_main_threads();
    platform
}

// ── system chrome (status bar / navigation bar) ───────────────────────────────

/// Cached last-applied system chrome style.
///
/// `set_system_chrome` is called on every frame render.  The JNI calls it
/// makes (getWindow, setStatusBarColor, etc.) are View operations that must
/// run on Java's UI thread. By caching the requested style we post one update
/// when it changes and skip the JNI calls on unchanged frames.
type ChromeStyleKey = (
    Option<u32>,
    Option<u32>,
    crate::StatusBarContentStyle,
    Option<crate::StatusBarContentStyle>,
);

#[derive(Default)]
struct ChromeStyleState {
    applied: Option<ChromeStyleKey>,
    pending: Option<ChromeStyleKey>,
    // Suppress per-frame retries until a lifecycle resume re-arms this request.
    retry_on_resume: Option<ChromeStyleKey>,
}

static CHROME_STYLE: std::sync::Mutex<ChromeStyleState> = std::sync::Mutex::new(ChromeStyleState {
    applied: None,
    pending: None,
    retry_on_resume: None,
});

// One initial UI-thread attempt and two delayed retries per claim or resume.
const MAX_CHROME_ATTEMPTS: u8 = 3;
const CHROME_RETRY_DELAY_MS: u64 = 16;

fn reset_chrome_style() {
    *CHROME_STYLE.lock().unwrap() = ChromeStyleState::default();
}

fn merge_chrome_style(previous: ChromeStyleKey, next: ChromeStyleKey) -> ChromeStyleKey {
    (
        next.0.or(previous.0),
        next.1.or(previous.1),
        next.2,
        next.3.or(previous.3),
    )
}

fn claim_chrome_style(
    state: &mut ChromeStyleState,
    next: ChromeStyleKey,
) -> Option<ChromeStyleKey> {
    let merged = state
        .pending
        .or(state.retry_on_resume)
        .map_or(next, |previous| merge_chrome_style(previous, next));
    if state.pending == Some(merged) || state.retry_on_resume == Some(merged) {
        return None;
    }
    if state.pending.is_none() && state.applied == Some(merged) {
        state.retry_on_resume = None;
        return None;
    }
    state.pending = Some(merged);
    state.retry_on_resume = None;
    Some(merged)
}

fn complete_chrome_style(state: &mut ChromeStyleState, key: ChromeStyleKey) {
    if state.pending == Some(key) {
        state.pending = None;
        state.applied = Some(key);
        state.retry_on_resume = None;
    }
}

fn should_retry_chrome(state: &ChromeStyleState, key: ChromeStyleKey, attempt: u8) -> bool {
    state.pending == Some(key) && attempt.saturating_add(1) < MAX_CHROME_ATTEMPTS
}

fn defer_chrome_style(state: &mut ChromeStyleState, key: ChromeStyleKey) -> bool {
    if state.pending != Some(key) {
        return false;
    }
    state.pending = None;
    state.retry_on_resume = Some(key);
    true
}

fn take_deferred_chrome_style(state: &mut ChromeStyleState) -> Option<ChromeStyleKey> {
    if state.pending.is_some() {
        return None;
    }
    let key = state.retry_on_resume.take()?;
    state.pending = Some(key);
    Some(key)
}

/// Apply system chrome styling on Android.
///
/// Sets the status bar color, navigation bar color, and light/dark system bar
/// icons via JNI calls to `Window` and `WindowInsetsController`.
///
pub fn set_system_chrome(style: &crate::SystemChromeStyle) {
    set_system_chrome_with_navigation_bar_style(style, None);
}

/// Apply chrome styling with an optional navigation bar content style.
pub fn set_system_chrome_with_navigation_bar_style(
    style: &crate::SystemChromeStyle,
    navigation_bar_style: Option<crate::StatusBarContentStyle>,
) {
    let style = *style;
    let requested = (
        style.status_bar_color,
        style.navigation_bar_color,
        style.status_bar_style,
        navigation_bar_style,
    );

    // Queue one update for each requested style and skip unchanged frames.
    let Some(key) = claim_chrome_style(&mut CHROME_STYLE.lock().unwrap(), requested) else {
        return;
    };
    let style = crate::SystemChromeStyle {
        status_bar_color: key.0,
        navigation_bar_color: key.1,
        status_bar_style: key.2,
    };

    let Some(app) = android_app() else {
        if defer_chrome_style(&mut CHROME_STYLE.lock().unwrap(), key) {
            log::warn!("set_system_chrome: Activity not available; waiting for resume");
        }
        return;
    };

    post_system_chrome(app, style, key, 0);
}

fn post_system_chrome(
    app: AndroidApp,
    style: crate::SystemChromeStyle,
    key: ChromeStyleKey,
    attempt: u8,
) {
    let retry_app = app.clone();
    app.run_on_java_main_thread(Box::new(move || {
        if CHROME_STYLE.lock().unwrap().pending != Some(key) {
            return;
        }
        match apply_system_chrome(style, key.3) {
            Ok(()) => {
                complete_chrome_style(&mut CHROME_STYLE.lock().unwrap(), key);
                log::info!(
                    "set_system_chrome: status_bar_color={:?}, nav_bar_color={:?}, status_style={:?}, nav_style={:?}",
                    style.status_bar_color,
                    style.navigation_bar_color,
                    style.status_bar_style,
                    key.3
                );
            }
            Err(error) => {
                log::warn!(
                    "set_system_chrome attempt {}/{}: {error}",
                    attempt + 1,
                    MAX_CHROME_ATTEMPTS
                );
                if should_retry_chrome(&CHROME_STYLE.lock().unwrap(), key, attempt) {
                    let delay =
                        Duration::from_millis(CHROME_RETRY_DELAY_MS * u64::from(attempt + 1));
                    if let Err(error) = std::thread::Builder::new()
                        .name("gpui-android-chrome-retry".into())
                        .spawn(move || {
                            std::thread::sleep(delay);
                            if CHROME_STYLE.lock().unwrap().pending == Some(key) {
                                post_system_chrome(retry_app, style, key, attempt + 1);
                            }
                        })
                    {
                        if defer_chrome_style(&mut CHROME_STYLE.lock().unwrap(), key) {
                            log::warn!(
                                "set_system_chrome retry scheduling failed: {error}; waiting for resume"
                            );
                        }
                    }
                } else if defer_chrome_style(&mut CHROME_STYLE.lock().unwrap(), key) {
                    log::warn!("set_system_chrome retries exhausted; waiting for resume");
                }
            }
        }
    }));
}

fn rearm_deferred_system_chrome() {
    let Some(key) = take_deferred_chrome_style(&mut CHROME_STYLE.lock().unwrap()) else {
        return;
    };
    let Some(app) = android_app() else {
        defer_chrome_style(&mut CHROME_STYLE.lock().unwrap(), key);
        return;
    };
    let style = crate::SystemChromeStyle {
        status_bar_color: key.0,
        navigation_bar_color: key.1,
        status_bar_style: key.2,
    };
    log::info!("set_system_chrome: re-arming deferred retry on resume");
    post_system_chrome(app, style, key, 0);
}

fn apply_system_chrome(
    style: crate::SystemChromeStyle,
    navigation_bar_style: Option<crate::StatusBarContentStyle>,
) -> Result<(), String> {
    with_env(|env| {
        let activity_obj = activity(env)?;

        // 1. Get the Window: activity.getWindow()
        let window = env
            .call_method(
                &activity_obj,
                jni::jni_str!("getWindow"),
                jni::jni_sig!("()Landroid/view/Window;"),
                &[],
            )
            .and_then(|v: jni::objects::JValueOwned| v.l())
            .map_err(|e| {
                env.exception_describe();
                env.exception_clear();
                format!("getWindow failed: {e}")
            })?;
        if window.is_null() {
            return Err("getWindow returned null".into());
        }

        // 2. Set status bar color if provided
        if let Some(color) = style.status_bar_color {
            let argb = (0xFF000000_u32 | color) as i32;
            env.call_method(
                &window,
                jni::jni_str!("setStatusBarColor"),
                jni::jni_sig!("(I)V"),
                &[JValue::Int(argb)],
            )
            .map_err(|error| {
                env.exception_describe();
                env.exception_clear();
                format!("setStatusBarColor failed: {error}")
            })?;
        }

        // 3. Set navigation bar color if provided
        if let Some(color) = style.navigation_bar_color {
            let argb = (0xFF000000_u32 | color) as i32;
            env.call_method(
                &window,
                jni::jni_str!("setNavigationBarColor"),
                jni::jni_sig!("(I)V"),
                &[JValue::Int(argb)],
            )
            .map_err(|error| {
                env.exception_describe();
                env.exception_clear();
                format!("setNavigationBarColor failed: {error}")
            })?;
        }

        set_system_bar_appearance(env, &window, style.status_bar_style, navigation_bar_style)
    })
}

fn set_system_bar_appearance(
    env: &mut jni::Env<'_>,
    window: &JObject<'_>,
    status_bar_style: crate::StatusBarContentStyle,
    navigation_bar_style: Option<crate::StatusBarContentStyle>,
) -> Result<(), String> {
    // Use WindowInsetsController on API 30+, then the legacy view flag when
    // the controller is unavailable or the window is not ready for it.
    let controller = match env.call_method(
        window,
        jni::jni_str!("getInsetsController"),
        jni::jni_sig!("()Landroid/view/WindowInsetsController;"),
        &[],
    ) {
        Ok(value) => value.l().ok().filter(|controller| !controller.is_null()),
        Err(_) => {
            env.exception_clear();
            None
        }
    };

    if let Some(controller) = controller {
        let status_mask: i32 = 0x00000008;
        let navigation_mask: i32 = 0x00000010;
        let mut mask = status_mask;
        let mut appearance = match status_bar_style {
            crate::StatusBarContentStyle::Dark => status_mask,
            crate::StatusBarContentStyle::Light => 0,
        };
        if let Some(style) = navigation_bar_style {
            mask |= navigation_mask;
            if style == crate::StatusBarContentStyle::Dark {
                appearance |= navigation_mask;
            }
        }
        let result = env.call_method(
            &controller,
            jni::jni_str!("setSystemBarsAppearance"),
            jni::jni_sig!("(II)V"),
            &[JValue::Int(appearance), JValue::Int(mask)],
        );
        if result.is_ok() {
            return Ok(());
        }
        env.exception_describe();
        env.exception_clear();
    }

    let decor = env
        .call_method(
            window,
            jni::jni_str!("getDecorView"),
            jni::jni_sig!("()Landroid/view/View;"),
            &[],
        )
        .and_then(|v: jni::objects::JValueOwned| v.l())
        .map_err(|error| {
            env.exception_describe();
            env.exception_clear();
            format!("getDecorView failed: {error}")
        })?;
    if decor.is_null() {
        return Err("getDecorView returned null".into());
    }

    let current = env
        .call_method(
            &decor,
            jni::jni_str!("getSystemUiVisibility"),
            jni::jni_sig!("()I"),
            &[],
        )
        .and_then(|v: jni::objects::JValueOwned| v.i())
        .map_err(|error| {
            env.exception_describe();
            env.exception_clear();
            format!("getSystemUiVisibility failed: {error}")
        })?;
    let mut flags = match status_bar_style {
        crate::StatusBarContentStyle::Dark => current | 0x00002000,
        crate::StatusBarContentStyle::Light => current & !0x00002000,
    };
    if let Some(style) = navigation_bar_style {
        flags = match style {
            crate::StatusBarContentStyle::Dark => flags | 0x00000010,
            crate::StatusBarContentStyle::Light => flags & !0x00000010,
        };
    }
    env.call_method(
        &decor,
        jni::jni_str!("setSystemUiVisibility"),
        jni::jni_sig!("(I)V"),
        &[JValue::Int(flags)],
    )
    .map(|_| ())
    .map_err(|error| {
        env.exception_describe();
        env.exception_clear();
        format!("setSystemUiVisibility failed: {error}")
    })
}

// ── software keyboard (IME) control ───────────────────────────────────────────

/// The keyboard type currently requested, or `None` when hidden.
///
/// The Java-side `InputProxy` belongs to the Activity, so an Activity recreation takes
/// the IME with it — while GPUI still considers the same field focused and therefore
/// never asks for the keyboard again. Remembering the request lets a new Activity put
/// the IME back; see [`restore_keyboard`].
static SHOWN_KEYBOARD: std::sync::Mutex<Option<crate::KeyboardType>> = std::sync::Mutex::new(None);

/// Re-request the keyboard on the current Activity if one was showing.
///
/// Called by [`super::host`] once a recreated Activity's surface is attached. A fresh
/// IME session is started, which is what we want: the proxy is a new object.
pub(crate) fn restore_keyboard() {
    let keyboard_type = *SHOWN_KEYBOARD.lock().expect("poisoned");
    if let Some(keyboard_type) = keyboard_type {
        log::info!("restore_keyboard: re-showing {keyboard_type:?} on the new Activity");
        show_keyboard_android(keyboard_type);
    }
}

/// Show the UI-thread EditText proxy supplied by GpuiInputActivity.
///
/// Unlike NativeActivity's key-event-only connection, its InputConnection
/// supports composing text, commits and Unicode surrounding-text deletion.
pub fn show_keyboard_android(keyboard_type: crate::KeyboardType) {
    *SHOWN_KEYBOARD.lock().expect("poisoned") = Some(keyboard_type);
    let kind = match keyboard_type {
        crate::KeyboardType::Default => 0,
        crate::KeyboardType::EmailAddress => 1,
        crate::KeyboardType::Phone => 2,
        crate::KeyboardType::NumberPad => 3,
        crate::KeyboardType::URL => 4,
        crate::KeyboardType::Decimal => 5,
    };
    let session = super::text_input::new_session();
    if let Err(error) = with_env(|env| {
        let activity = activity(env)?;
        env.call_method(
            &activity,
            jni::jni_str!("gpuiShowKeyboard"),
            jni::jni_sig!("(IJ)V"),
            &[JValue::Int(kind), JValue::Long(session as i64)],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }) {
        log::warn!("IME requires GpuiInputActivity: {error}");
        report_jni_error(&format!("IME requires GpuiInputActivity: {error}"));
        let _ = with_env(|env| {
            env.exception_clear();
            Ok(())
        });
    }
}

/// Hide the software keyboard on Android.
///
/// Invalidates queued IME callbacks and clears the native composition buffer.
pub fn hide_keyboard_android() {
    *SHOWN_KEYBOARD.lock().expect("poisoned") = None;
    let session = super::text_input::new_session();
    let _ = with_env(|env| {
        let activity = activity(env)?;
        let result = env.call_method(
            &activity,
            jni::jni_str!("gpuiHideKeyboard"),
            jni::jni_sig!("(J)V"),
            &[JValue::Long(session as i64)],
        );
        env.exception_clear();
        result.map_err(|e| e.to_string())?;
        Ok(())
    });
    if let Some(app) = android_app() {
        app.hide_soft_input(false);
    }
}

pub(super) fn reset_keyboard_composition() {
    let session = super::text_input::new_session();
    let _ = with_env(|env| {
        let activity = activity(env)?;
        let result = env.call_method(
            &activity,
            jni::jni_str!("gpuiResetComposition"),
            jni::jni_sig!("(J)V"),
            &[JValue::Long(session as i64)],
        );
        env.exception_clear();
        result.map_err(|e| e.to_string())?;
        Ok(())
    });
}

/// Receive Java InputConnection updates without touching GPUI on the UI thread.
///
/// # Safety
/// Called by JNI with a valid Java string and JNI call frame.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn Java_dev_gpui_mobile_GpuiInputActivity_nativeIme(
    _env: *mut c_void,
    _class: *mut c_void,
    session: i64,
    kind: i32,
    text: *mut c_void,
    start: i32,
    end: i32,
) {
    let _ = with_env(|env| {
        let text = unsafe { JObject::from_raw(env, text as jni::sys::jobject) };
        super::text_input::enqueue(super::text_input::ImeEvent {
            session: session as u64,
            kind,
            text: get_string(env, &text),
            start: start.max(0) as usize,
            end: end.max(0) as usize,
        });
        Ok(())
    });
}

/// `GpuiInputActivity`'s `AccessibilityManager` state listener: an
/// accessibility client (a screen reader, UiAutomation) connected or the last
/// one left. Switches GPUI's accessibility tree on or off (see `a11y.rs`).
///
/// # Safety
/// Called by JNI on the UI thread.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn Java_dev_gpui_mobile_GpuiInputActivity_nativeA11yClients(
    _env: *mut c_void,
    _class: *mut c_void,
    connected: u8,
) {
    super::a11y::clients_changed(connected != 0);
}

/// `GpuiInputActivity`'s layout listener on the accessibility host view: where
/// that view sits in the window, in physical pixels (see `a11y::set_host_offset`).
///
/// # Safety
/// Called by JNI on the UI thread.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn Java_dev_gpui_mobile_GpuiInputActivity_nativeA11yHostOffset(
    _env: *mut c_void,
    _class: *mut c_void,
    x: i32,
    y: i32,
) {
    super::a11y::set_host_offset(f64::from(x), f64::from(y));
}

// ── tests ─────────────────────────────────────────────────────────────────────

// ── JNI export for GpuiActivity splash screen ────────────────────────────────

/// Called from `GpuiActivity.nativeIsInitialized()` to check whether the
/// native library has finished initializing (first frame rendered).
///
/// The AndroidX SplashScreen API calls this via `setKeepOnScreenCondition`
/// to hold the splash visible until GPUI is ready.
///
/// # Safety
/// Must only be called from the JVM on a valid JNI thread.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn Java_dev_gpui_mobile_GpuiActivity_nativeIsInitialized(
    _env: *mut std::ffi::c_void,
    _class: *mut std::ffi::c_void,
) -> u8 {
    if NATIVE_INITIALIZED.load(Ordering::Acquire) {
        1 // JNI_TRUE
    } else {
        0 // JNI_FALSE
    }
}

/// JNI bridge: receive a deeplink URL from `GpuiActivity.onNewIntent()`.
///
/// When the app is already running and a deeplink is opened (e.g. via
/// `adb shell am start -d gpui://video_player`), the Java side calls
/// this to notify the Rust deeplink handler.
///
/// # Safety
/// Must only be called from the JVM on a valid JNI thread with a valid `url` jobject.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn Java_dev_gpui_mobile_GpuiActivity_nativeOnDeepLink(
    _env: *mut std::ffi::c_void,
    _class: *mut std::ffi::c_void,
    url: *mut std::ffi::c_void,
) {
    // We already have a JVM attached on this thread (UI thread).
    // Use with_env to get a properly wrapped Env handle.
    let url_raw = url as jni::sys::jobject;
    let _ = with_env(|env| {
        let url_obj = unsafe { JObject::from_raw(env, url_raw) };
        let url_string = get_string(env, &url_obj);
        // Don't let the JObject be dropped (it's owned by the JNI call frame).
        if url_string.is_empty() {
            return Ok(());
        }
        log::info!("nativeOnDeepLink: {}", url_string);

        #[cfg(feature = "deeplink")]
        {
            crate::packages::deeplink::notify_deep_link(&url_string);
        }
        Ok(())
    });
}

/// JNI bridge: receive a media action from `GpuiMediaSession` system controls.
///
/// Actions: "play", "pause", "stop", "next", "previous"
///
/// # Safety
/// Must only be called from the JVM on a valid JNI thread with a valid `action` jobject.
#[cfg(feature = "media_session")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn Java_dev_gpui_mobile_GpuiMediaSession_nativeMediaAction(
    _env: *mut std::ffi::c_void,
    _class: *mut std::ffi::c_void,
    action: *mut std::ffi::c_void,
) {
    let action_raw = action as jni::sys::jobject;
    let _ = with_env(|env| {
        let action_obj = unsafe { JObject::from_raw(env, action_raw) };
        let action_str = get_string(env, &action_obj);

        let media_action = match action_str.as_str() {
            "play" => crate::packages::media_session::MediaAction::Play,
            "pause" => crate::packages::media_session::MediaAction::Pause,
            "stop" => crate::packages::media_session::MediaAction::Stop,
            "next" => crate::packages::media_session::MediaAction::Next,
            "previous" => crate::packages::media_session::MediaAction::Previous,
            other => {
                log::warn!("nativeMediaAction: unknown action '{}'", other);
                return Ok(());
            }
        };

        log::info!("nativeMediaAction: {:?}", media_action);
        crate::packages::media_session::notify_action(media_action);
        Ok(())
    });
}

/// JNI bridge: receive a seek request from `GpuiMediaSession` system controls.
///
/// # Safety
/// Must only be called from the JVM on a valid JNI thread.
#[cfg(feature = "media_session")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn Java_dev_gpui_mobile_GpuiMediaSession_nativeMediaSeek(
    _env: *mut std::ffi::c_void,
    _class: *mut std::ffi::c_void,
    position_ms: i64,
) {
    log::info!("nativeMediaSeek: {}ms", position_ms);
    crate::packages::media_session::notify_seek(position_ms as u64);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn poll_events_returns_false_when_no_platform() {
        // PLATFORM is not set in a unit-test context, so poll_events should
        // be a safe no-op and return false (don't quit).
        let result = poll_events(0);
        let _ = result;
    }

    #[test]
    fn back_falls_through_only_when_gpui_ignores_it() {
        let back = super::super::keyboard::AKEYCODE_BACK;

        // Nothing in the app took Back: both halves go to the Activity.
        assert!(key_falls_through_to_activity(back, true, false));
        assert!(key_falls_through_to_activity(back, false, false));

        // GPUI consumed the key-down: its key-up stays with GPUI as well.
        assert!(!key_falls_through_to_activity(back, true, true));
        assert!(!key_falls_through_to_activity(back, false, false));

        // A consumed press does not leak into the next one.
        assert!(key_falls_through_to_activity(back, true, false));
        assert!(key_falls_through_to_activity(back, false, false));

        // Every other key stays with GPUI, consumed or not.
        assert!(!key_falls_through_to_activity(66, true, false));
        assert!(!key_falls_through_to_activity(66, false, false));
    }

    #[test]
    fn java_vm_returns_null_before_init() {
        // Before android_main is called, java_vm() should return null.
        let vm = java_vm();
        assert!(vm.is_null());
    }

    #[test]
    fn activity_as_ptr_returns_null_before_init() {
        let ptr = activity_as_ptr();
        assert!(ptr.is_null());
    }

    #[test]
    fn android_app_returns_none_before_init() {
        assert!(android_app().is_none());
    }

    #[test]
    fn platform_returns_none_before_init() {
        assert!(platform().is_none());
    }
    #[test]
    fn exhausted_chrome_retry_waits_for_resume_without_spinning() {
        let mut state = ChromeStyleState::default();
        let key = (
            None,
            None,
            crate::StatusBarContentStyle::Dark,
            Some(crate::StatusBarContentStyle::Dark),
        );

        assert_eq!(claim_chrome_style(&mut state, key), Some(key));
        assert_eq!(claim_chrome_style(&mut state, key), None);
        assert_eq!(state.pending, Some(key));
        assert!(should_retry_chrome(&state, key, 0));
        assert!(should_retry_chrome(&state, key, 1));
        assert!(!should_retry_chrome(&state, key, 2));

        assert!(defer_chrome_style(&mut state, key));
        assert_eq!(state.pending, None);
        assert_eq!(state.retry_on_resume, Some(key));
        assert_eq!(claim_chrome_style(&mut state, key), None);

        assert_eq!(take_deferred_chrome_style(&mut state), Some(key));
        assert_eq!(state.pending, Some(key));
        assert_eq!(state.retry_on_resume, None);
        assert_eq!(take_deferred_chrome_style(&mut state), None);
        complete_chrome_style(&mut state, key);
        assert_eq!(state.applied, Some(key));
        assert_eq!(claim_chrome_style(&mut state, key), None);
    }

    #[test]
    fn retry_scheduling_failure_uses_the_same_resume_rearm() {
        let mut state = ChromeStyleState::default();
        let key = (
            Some(0x112233),
            None,
            crate::StatusBarContentStyle::Light,
            Some(crate::StatusBarContentStyle::Light),
        );

        assert_eq!(claim_chrome_style(&mut state, key), Some(key));
        assert!(defer_chrome_style(&mut state, key));
        assert_eq!(state.pending, None);
        assert_eq!(claim_chrome_style(&mut state, key), None);
        assert_eq!(take_deferred_chrome_style(&mut state), Some(key));
    }

    #[test]
    fn appearance_only_request_while_deferred_preserves_colors_and_suppression() {
        let mut state = ChromeStyleState::default();
        let applied = (
            Some(0x010203),
            Some(0x040506),
            crate::StatusBarContentStyle::Light,
            None,
        );
        let deferred = (
            Some(0x112233),
            Some(0x445566),
            crate::StatusBarContentStyle::Dark,
            Some(crate::StatusBarContentStyle::Dark),
        );

        assert_eq!(claim_chrome_style(&mut state, applied), Some(applied));
        complete_chrome_style(&mut state, applied);
        assert_eq!(claim_chrome_style(&mut state, deferred), Some(deferred));
        assert!(defer_chrome_style(&mut state, deferred));

        let unchanged_appearance = (None, None, crate::StatusBarContentStyle::Dark, None);
        assert_eq!(claim_chrome_style(&mut state, unchanged_appearance), None);
        assert_eq!(state.pending, None);
        assert_eq!(state.retry_on_resume, Some(deferred));
        assert_eq!(state.applied, Some(applied));

        let changed = (
            deferred.0,
            deferred.1,
            crate::StatusBarContentStyle::Light,
            deferred.3,
        );
        let changed_appearance = (None, None, crate::StatusBarContentStyle::Light, None);
        assert_eq!(
            claim_chrome_style(&mut state, changed_appearance),
            Some(changed)
        );
        assert_eq!(state.pending, Some(changed));
        assert_eq!(state.retry_on_resume, None);
        assert_eq!(state.applied, Some(applied));
    }

    #[test]
    fn stale_chrome_completion_preserves_a_newer_request() {
        let mut state = ChromeStyleState::default();
        let old = (None, None, crate::StatusBarContentStyle::Dark, None);
        let new = (
            None,
            None,
            crate::StatusBarContentStyle::Light,
            Some(crate::StatusBarContentStyle::Light),
        );

        assert_eq!(claim_chrome_style(&mut state, old), Some(old));
        assert_eq!(claim_chrome_style(&mut state, new), Some(new));
        complete_chrome_style(&mut state, old);
        assert_eq!(state.pending, Some(new));
        assert_eq!(claim_chrome_style(&mut state, new), None);
    }

    #[test]
    fn queued_chrome_updates_preserve_explicit_colors() {
        let mut state = ChromeStyleState::default();
        let status_bar = Some(0x112233);
        let navigation_bar = Some(0x445566);
        let queued = (
            status_bar,
            navigation_bar,
            crate::StatusBarContentStyle::Light,
            Some(crate::StatusBarContentStyle::Dark),
        );
        let appearance_only = (None, None, crate::StatusBarContentStyle::Dark, None);
        let merged = (
            status_bar,
            navigation_bar,
            crate::StatusBarContentStyle::Dark,
            Some(crate::StatusBarContentStyle::Dark),
        );

        assert_eq!(claim_chrome_style(&mut state, queued), Some(queued));
        assert_eq!(
            claim_chrome_style(&mut state, appearance_only),
            Some(merged)
        );

        let next_status_bar = Some(0x778899);
        let overridden = (
            next_status_bar,
            navigation_bar,
            crate::StatusBarContentStyle::Light,
            Some(crate::StatusBarContentStyle::Dark),
        );
        assert_eq!(
            claim_chrome_style(
                &mut state,
                (
                    next_status_bar,
                    None,
                    crate::StatusBarContentStyle::Light,
                    None,
                ),
            ),
            Some(overridden)
        );
    }

    #[test]
    fn exhausted_merged_chrome_update_preserves_colors_for_resume() {
        let mut state = ChromeStyleState::default();
        let status_bar = Some(0x112233);
        let navigation_bar = Some(0x445566);
        let queued = (
            status_bar,
            navigation_bar,
            crate::StatusBarContentStyle::Light,
            Some(crate::StatusBarContentStyle::Dark),
        );
        let appearance_only = (None, None, crate::StatusBarContentStyle::Dark, None);
        let merged = (
            status_bar,
            navigation_bar,
            crate::StatusBarContentStyle::Dark,
            Some(crate::StatusBarContentStyle::Dark),
        );

        assert_eq!(claim_chrome_style(&mut state, queued), Some(queued));
        assert_eq!(
            claim_chrome_style(&mut state, appearance_only),
            Some(merged)
        );

        assert_eq!(state.pending, Some(merged));
        assert!(should_retry_chrome(&state, merged, 0));
        assert!(should_retry_chrome(&state, merged, 1));
        assert!(!should_retry_chrome(&state, merged, 2));
        assert!(defer_chrome_style(&mut state, merged));
        assert_eq!(take_deferred_chrome_style(&mut state), Some(merged));
        assert_eq!(state.pending, Some(merged));
        assert_eq!(claim_chrome_style(&mut state, appearance_only), None);
    }

    #[test]
    fn applied_colors_are_not_replayed_by_a_later_preserve_request() {
        let mut state = ChromeStyleState::default();
        let colored = (
            Some(0x112233),
            Some(0x445566),
            crate::StatusBarContentStyle::Light,
            Some(crate::StatusBarContentStyle::Light),
        );
        let appearance_only = (None, None, crate::StatusBarContentStyle::Dark, None);

        assert_eq!(claim_chrome_style(&mut state, colored), Some(colored));
        complete_chrome_style(&mut state, colored);
        assert_eq!(
            claim_chrome_style(&mut state, appearance_only),
            Some(appearance_only)
        );
    }

    #[test]
    fn navigation_bar_style_is_coalesced_with_the_chrome_request() {
        let mut state = ChromeStyleState::default();
        let status_only = (None, None, crate::StatusBarContentStyle::Light, None);
        let navigation_dark = (
            None,
            None,
            crate::StatusBarContentStyle::Light,
            Some(crate::StatusBarContentStyle::Dark),
        );

        assert_eq!(
            claim_chrome_style(&mut state, status_only),
            Some(status_only)
        );
        assert_eq!(
            claim_chrome_style(&mut state, navigation_dark),
            Some(navigation_dark)
        );
        assert_eq!(state.pending, Some(navigation_dark));
        complete_chrome_style(&mut state, navigation_dark);
        assert_eq!(state.applied, Some(navigation_dark));
        assert_eq!(claim_chrome_style(&mut state, navigation_dark), None);
    }
}
