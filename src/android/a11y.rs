//! Accessibility on Android: GPUI's AccessKit tree, exposed through
//! `accesskit_android`'s injecting adapter.
//!
//! The adapter sets an `AccessibilityDelegate` on the activity's content view
//! (the view NativeActivity draws its surface into). From then on Android's
//! accessibility clients (TalkBack, UiAutomator and so Appium) ask that view
//! for a virtual node tree, and AccessKit answers from the `TreeUpdate`s GPUI
//! pushes through [`PlatformWindow::a11y_tree_update`].
//!
//! Threads: Android calls the adapter on the Java UI thread
//! (`createAccessibilityNodeInfo`, `performAction`); GPUI runs on the
//! native-activity thread. The [`A11yCallbacks`] GPUI hands over are `Send` and
//! only flip an atomic flag / push onto a channel, so they are safe to run on
//! the UI thread. `InjectingAdapter::update_if_active` is called from the GPUI
//! thread and posts its events to the UI thread itself.
//!
//! Switching the tree off: GPUI rebuilds and pushes the whole tree on every
//! frame while it is "active", and `accesskit_android` 0.7 never tells it to
//! stop (a client disconnecting is not reported to the view). The activity
//! forwards `AccessibilityManager`'s enabled state instead
//! ([`clients_changed`]): UiAutomation (`uiautomator dump`, Appium) and screen
//! readers all turn that state on while connected and off after the last one
//! leaves. Off calls GPUI's `deactivation` callback, so frames stop building
//! the tree; on again calls `activation`, so they start again. The adapter
//! itself stays installed and keeps the last tree, which only a client that
//! connects in the next few frames can see.
//!
//! [`PlatformWindow::a11y_tree_update`]: gpui::PlatformWindow::a11y_tree_update

use accesskit_android::{jni as jni21, InjectingAdapter};
use gpui::accesskit::{ActionHandler, ActionRequest, ActivationHandler, Affine, Rect, TreeUpdate};
use gpui::A11yCallbacks;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

/// GPUI's activation and deactivation callbacks, and where the window is in
/// them; shared by the adapter's activation handler and [`clients_changed`].
struct Shared {
    activation: Mutex<Box<dyn Fn() -> Option<TreeUpdate> + Send + 'static>>,
    deactivation: Mutex<Box<dyn Fn() + Send + 'static>>,
    /// The adapter has asked for its initial tree. `accesskit_android` 0.7
    /// stays active from then on, so GPUI is not asked again by a client
    /// connecting later: [`clients_changed`] does that.
    adapter_active: AtomicBool,
    /// GPUI builds the tree: between its activation and deactivation.
    building: AtomicBool,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The installed adapter's callbacks, for the activity's native listener.
static CURRENT: Mutex<Option<Arc<Shared>>> = Mutex::new(None);

/// The window's size in physical pixels, for [`with_root_bounds`].
static ROOT_SIZE: Mutex<Option<(f64, f64)>> = Mutex::new(None);

/// Records the window's size in physical pixels. Called when the adapter is
/// installed and with every tree update, so a rotation is picked up.
pub(crate) fn set_root_size(width: f64, height: f64) {
    *lock(&ROOT_SIZE) = Some((width, height));
}

/// Where the accessibility host view sits in the window, in physical pixels.
/// See [`set_host_offset`].
static HOST_OFFSET: Mutex<(f64, f64)> = Mutex::new((0.0, 0.0));

/// Records where the host view (`GpuiInputActivity#gpuiA11yHost`) sits in the
/// window. Called from the activity on every layout pass that moves it.
///
/// NativeActivity draws into the whole window surface, so GPUI's bounds are
/// relative to the window's origin. `accesskit_android` adds the host view's
/// position on screen to them, and the host view is laid out below the status
/// bar (and beside a display cutout) when the window is not edge to edge, so
/// every node came out that much too low: UiAutomator and Appium tapped the
/// wrong element, and TalkBack's explore by touch read the wrong one.
pub(crate) fn set_host_offset(x: f64, y: f64) {
    let changed = {
        let mut offset = lock(&HOST_OFFSET);
        let changed = *offset != (x, y);
        *offset = (x, y);
        changed
    };
    // The tree reaches the adapter only with a frame. On a still screen none
    // may come for a while, so ask for one (the forced render typing uses) when
    // a client is reading the tree.
    if changed
        && lock(&CURRENT)
            .as_ref()
            .is_some_and(|shared| shared.building.load(Ordering::SeqCst))
    {
        crate::mark_text_input_dirty();
    }
}

/// Fixes up the tree's root node before it reaches the adapter:
///
/// - gives it the window's bounds when it has none. GPUI's root node
///   (`Role::Window`) carries no bounds, and `accesskit_android` reports the
///   host view with the root's bounds, so the host came out as `[0,0][0,0]`.
///   `uiautomator dump` does not mind, but Appium's UiAutomator2 server drops
///   an element with an empty rectangle together with all of its children, so
///   its page source ended at `android:id/content` and no GPUI node could be
///   found. Node bounds are in physical pixels from the window's origin (see
///   `gpui`'s `element.rs`), so the root is `0,0` to the window size.
/// - moves the tree from window coordinates to the host view's, by the host
///   view's offset in the window (see [`set_host_offset`]). The transform also
///   applies to hit testing, so explore by touch finds the node under the
///   finger.
pub(crate) fn with_root_bounds(update: TreeUpdate) -> TreeUpdate {
    let size = *lock(&ROOT_SIZE);
    let offset = *lock(&HOST_OFFSET);
    fix_root(update, size, offset)
}

/// [`with_root_bounds`] without the statics: `size` is the window in physical
/// pixels, `offset` the host view's position in the window.
fn fix_root(mut update: TreeUpdate, size: Option<(f64, f64)>, (dx, dy): (f64, f64)) -> TreeUpdate {
    let Some(root) = update.tree.as_ref().map(|tree| tree.root) else {
        return update;
    };
    for (id, node) in &mut update.nodes {
        if *id != root {
            continue;
        }
        if let (Some((width, height)), None) = (size, node.bounds()) {
            node.set_bounds(Rect {
                x0: 0.0,
                y0: 0.0,
                x1: width,
                y1: height,
            });
        }
        if dx != 0.0 || dy != 0.0 {
            // Applied after the root's own transform, if GPUI ever sets one.
            let shift = Affine::translate((-dx, -dy));
            let transform = match node.transform() {
                Some(own) => shift * *own,
                None => shift,
            };
            node.set_transform(transform);
        }
    }
    update
}

struct Activation(Arc<Shared>);

impl ActivationHandler for Activation {
    fn request_initial_tree(&mut self) -> Option<TreeUpdate> {
        // A client asked for the tree: the first one of the process, or a
        // hover event (which also asks).
        self.0.adapter_active.store(true, Ordering::SeqCst);
        self.0.building.store(true, Ordering::SeqCst);
        (lock(&self.0.activation))().map(with_root_bounds)
    }
}

/// `GpuiInputActivity`'s `AccessibilityManager` state listener: whether any
/// accessibility client (a screen reader, UiAutomation) is connected. Runs on
/// the Java UI thread.
pub(crate) fn clients_changed(connected: bool) {
    let Some(shared) = lock(&CURRENT).clone() else {
        return;
    };
    if connected {
        // The first connection of the process activates through the adapter
        // (`request_initial_tree`); this is a later one.
        if shared.adapter_active.load(Ordering::SeqCst)
            && !shared.building.swap(true, Ordering::SeqCst)
        {
            log::info!("a11y: a client connected again, GPUI builds the tree");
            let _ = (lock(&shared.activation))();
        }
    } else if shared.building.swap(false, Ordering::SeqCst) {
        log::info!("a11y: no client left, GPUI stops building the tree");
        (lock(&shared.deactivation))();
    }
}

struct Action(Box<dyn Fn(ActionRequest) + Send + 'static>);

impl ActionHandler for Action {
    fn do_action(&mut self, request: ActionRequest) {
        (self.0)(request)
    }
}

/// Attaches an AccessKit adapter to the activity's content view.
///
/// Returns `None` (accessibility stays off) when the JVM, the activity or the
/// view is not available, for example when the activity does not provide
/// `gpuiA11yHost` (it does not extend `GpuiInputActivity`). Called from the
/// GPUI thread when the window opens.
pub(crate) fn install(callbacks: A11yCallbacks) -> Option<InjectingAdapter> {
    let vm_ptr = super::jni::java_vm();
    let activity_ptr = super::jni::activity_as_ptr();
    if vm_ptr.is_null() || activity_ptr.is_null() {
        log::warn!("a11y: no JavaVM or activity, accessibility stays off");
        return None;
    }
    // SAFETY: both pointers come from android-activity and live as long as
    // the process (the activity one is a JNI global reference).
    let vm = match unsafe { jni21::JavaVM::from_raw(vm_ptr as *mut jni21::sys::JavaVM) } {
        Ok(vm) => vm,
        Err(err) => {
            log::warn!("a11y: JavaVM::from_raw failed ({err:?}), accessibility stays off");
            return None;
        }
    };
    let activity =
        unsafe { jni21::objects::JObject::from_raw(activity_ptr as jni21::sys::jobject) };
    let mut env = match vm.attach_current_thread() {
        Ok(env) => env,
        Err(err) => {
            log::warn!("a11y: attach_current_thread failed ({err:?}), accessibility stays off");
            return None;
        }
    };

    // GpuiInputActivity#gpuiA11yHost: the leaf view NativeActivity draws into.
    let host = match env
        .call_method(&activity, "gpuiA11yHost", "()Landroid/view/View;", &[])
        .and_then(|v| v.l())
    {
        Ok(host) if !host.is_null() => host,
        other => {
            let _ = env.exception_clear();
            let text =
                format!("a11y: gpuiA11yHost returned no view ({other:?}), accessibility stays off");
            log::warn!("{text}");
            super::jni::report_jni_error(&text);
            return None;
        }
    };

    let A11yCallbacks {
        activation,
        action,
        deactivation,
    } = callbacks;
    // AccessKit's Android adapter has no "deactivated" signal (a screen reader
    // disconnecting is not reported to the view): `clients_changed` calls
    // `deactivation` from the activity's AccessibilityManager listener.
    let shared = Arc::new(Shared {
        activation: Mutex::new(activation),
        deactivation: Mutex::new(deactivation),
        adapter_active: AtomicBool::new(false),
        building: AtomicBool::new(false),
    });
    // `InjectingAdapter::new` panics when its Java helper class cannot be
    // loaded (an `InMemoryDexClassLoader` failure seen on Android 8.1). A
    // panic here would take the whole app down, so keep accessibility off.
    let created = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        InjectingAdapter::new(&mut env, &host, Activation(shared.clone()), Action(action))
    }));
    match created {
        Ok(adapter) => {
            *lock(&CURRENT) = Some(shared);
            log::info!("a11y: AccessKit adapter attached to the content view");
            Some(adapter)
        }
        Err(_) => {
            *lock(&CURRENT) = None;
            // The `unwrap` that panicked left the Java exception pending.
            let detail = describe_pending_exception(&mut env);
            let text = format!(
                "a11y: AccessKit adapter failed to start, accessibility stays off: {detail}"
            );
            log::error!("{text}");
            super::jni::report_jni_error(&text);
            None
        }
    }
}

/// `toString()` of the pending Java exception, its cause and its suppressed
/// exceptions (a failed class load hides the real reason there); clears it.
fn describe_pending_exception(env: &mut jni21::JNIEnv) -> String {
    use jni21::objects::{JObject, JObjectArray};
    fn text(env: &mut jni21::JNIEnv, throwable: &JObject) -> String {
        env.call_method(throwable, "toString", "()Ljava/lang/String;", &[])
            .and_then(|v| v.l())
            .ok()
            .and_then(|s| env.get_string(&s.into()).ok().map(String::from))
            .unwrap_or_else(|| "?".into())
    }
    let Ok(throwable) = env.exception_occurred() else {
        return "no pending exception".into();
    };
    let _ = env.exception_clear();
    let throwable: JObject = throwable.into();
    let mut out = text(env, &throwable);
    if let Ok(suppressed) = env
        .call_method(&throwable, "getSuppressed", "()[Ljava/lang/Throwable;", &[])
        .and_then(|v| v.l())
    {
        let suppressed = JObjectArray::from(suppressed);
        let n = env.get_array_length(&suppressed).unwrap_or(0);
        for i in 0..n {
            if let Ok(item) = env.get_object_array_element(&suppressed, i) {
                out.push_str(" | suppressed: ");
                out.push_str(&text(env, &item));
            }
        }
    }
    if let Ok(cause) = env
        .call_method(&throwable, "getCause", "()Ljava/lang/Throwable;", &[])
        .and_then(|v| v.l())
    {
        if !cause.is_null() {
            out.push_str(" | cause: ");
            out.push_str(&text(env, &cause));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::accesskit::{Node, NodeId, Point, Role, Tree, TreeId};

    /// A window root with one button, the way GPUI sends it: the root has no bounds.
    fn update(root_transform: Option<Affine>) -> TreeUpdate {
        let mut root = Node::new(Role::Window);
        root.set_children(vec![NodeId(2)]);
        if let Some(t) = root_transform {
            root.set_transform(t);
        }
        let mut button = Node::new(Role::Button);
        button.set_bounds(Rect {
            x0: 10.0,
            y0: 200.0,
            x1: 110.0,
            y1: 300.0,
        });
        TreeUpdate {
            nodes: vec![(NodeId(1), root), (NodeId(2), button)],
            tree: Some(Tree::new(NodeId(1))),
            tree_id: TreeId::ROOT,
            focus: NodeId(1),
        }
    }

    fn root(update: &TreeUpdate) -> &Node {
        &update
            .nodes
            .iter()
            .find(|(id, _)| *id == NodeId(1))
            .unwrap()
            .1
    }

    #[test]
    fn root_gets_the_window_bounds_and_the_host_offset() {
        let fixed = fix_root(update(None), Some((1080.0, 2400.0)), (0.0, 128.0));
        assert_eq!(
            root(&fixed).bounds(),
            Some(Rect {
                x0: 0.0,
                y0: 0.0,
                x1: 1080.0,
                y1: 2400.0
            })
        );
        // A button drawn 200 px below the window top is 72 px below the host view.
        let t = *root(&fixed).transform().unwrap();
        assert_eq!(t * Point::new(10.0, 200.0), Point::new(10.0, 72.0));
    }

    #[test]
    fn no_offset_sets_no_transform() {
        let fixed = fix_root(update(None), Some((1080.0, 2400.0)), (0.0, 0.0));
        assert!(root(&fixed).transform().is_none());
    }

    #[test]
    fn the_offset_applies_after_the_roots_own_transform() {
        let fixed = fix_root(update(Some(Affine::scale(2.0))), None, (0.0, 128.0));
        let t = *root(&fixed).transform().unwrap();
        assert_eq!(t * Point::new(10.0, 100.0), Point::new(20.0, 72.0));
    }

    #[test]
    fn bounds_the_root_already_has_are_kept() {
        let mut u = update(None);
        u.nodes[0].1.set_bounds(Rect {
            x0: 0.0,
            y0: 0.0,
            x1: 10.0,
            y1: 10.0,
        });
        let fixed = fix_root(u, Some((1080.0, 2400.0)), (0.0, 0.0));
        assert_eq!(
            root(&fixed).bounds(),
            Some(Rect {
                x0: 0.0,
                y0: 0.0,
                x1: 10.0,
                y1: 10.0
            })
        );
    }
}
