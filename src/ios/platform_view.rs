//! iOS platform view implementation.
//!
//! Embeds native iOS `UIView` instances in the GPUI render tree using
//! hybrid composition. The factory creates each view on the main thread and
//! adds it as a subview of the GPUI window's Metal view, so it sits on top
//! of everything GPUI draws: GPUI content cannot draw over a native view.

use crate::platform_view::{
    PlatformView, PlatformViewBounds, PlatformViewFactory, PlatformViewId, PlatformViewParams,
};
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(target_os = "ios")]
use objc2::runtime::AnyObject;
use objc2::{class, msg_send};

#[cfg(target_os = "ios")]
use super::cg_types::ObjcCGRect;

/// iOS implementation of a platform view.
///
/// Wraps a `UIView` instance. [`IosPlatformViewFactory`] inserts it into
/// the window on creation, on top of the Metal view; `new` alone leaves it
/// outside any hierarchy.
pub struct IosPlatformView {
    id: PlatformViewId,
    view_type: String,
    /// Pointer to the Objective-C UIView instance.
    /// Null if disposed.
    #[cfg(target_os = "ios")]
    native_view: std::sync::Mutex<*mut AnyObject>,
    /// The layer the view was created with to show its content (the
    /// `AVPlayerLayer` or the capture preview layer), or null. The view's
    /// layer holds it as a sublayer and keeps it alive.
    #[cfg(target_os = "ios")]
    content_layer: *mut AnyObject,
    disposed: AtomicBool,
    /// Whether this view has been inserted into the window's view hierarchy.
    inserted: AtomicBool,
    bounds: std::sync::Mutex<PlatformViewBounds>,
}

// Safety: nothing here dispatches to the main thread. The factory refuses to
// create a view off it; after that, callers must make every UIKit-touching
// call (bounds, visibility, z-index, dispose) on the main thread.
unsafe impl Send for IosPlatformView {}
unsafe impl Sync for IosPlatformView {}

impl IosPlatformView {
    /// Create a new iOS platform view.
    ///
    /// The UIView is allocated and initialized with the given bounds, but
    /// is not added to any view hierarchy; [`Self::insert_into_window`]
    /// does that.
    #[cfg(target_os = "ios")]
    pub fn new(view_type: &str, params: &PlatformViewParams) -> Result<Self, String> {
        let id = PlatformViewId::next();

        let (native_view, content_layer) =
            Self::create_native_view(view_type, &params.bounds, params)?;

        let view = Self {
            id,
            view_type: view_type.to_string(),
            native_view: std::sync::Mutex::new(native_view),
            content_layer,
            disposed: AtomicBool::new(false),
            inserted: AtomicBool::new(false),
            bounds: std::sync::Mutex::new(params.bounds),
        };
        view.frame_content_layer(&params.bounds);
        Ok(view)
    }

    /// Create the native UIView via Objective-C runtime.
    ///
    /// Dispatches to type-specific creation for known view types:
    /// - "video_player": Creates UIView with AVPlayerLayer (requires player_id in params)
    /// - "webview": Creates WKWebView (uses url/html from params)
    /// - "camera_preview": Creates UIView with AVCaptureVideoPreviewLayer (requires session_id in params)
    /// - Default: Creates a generic UIView container
    ///
    /// Returns the view and its content layer (null when the view has none).
    #[cfg(target_os = "ios")]
    fn create_native_view(
        view_type: &str,
        bounds: &PlatformViewBounds,
        params: &PlatformViewParams,
    ) -> Result<(*mut AnyObject, *mut AnyObject), String> {
        unsafe {
            let frame = ObjcCGRect::from(*bounds);
            let none = std::ptr::null_mut();

            let (view, content_layer) = match view_type {
                "video_player" => Self::create_video_player_view(frame, params)?,
                "webview" => (Self::create_webview_view(frame, params)?, none),
                "camera_preview" => Self::create_camera_preview_view(frame, params)?,
                _ => (Self::create_generic_view(frame)?, none),
            };

            if view.is_null() {
                return Err(format!("Failed to create UIView for type '{}'", view_type));
            }

            // Clip to bounds
            let _: () = msg_send![view, setClipsToBounds: true];

            log::info!(
                "IosPlatformView: created native UIView for type '{}' at ({}, {}, {}, {})",
                view_type,
                bounds.x,
                bounds.y,
                bounds.width,
                bounds.height,
            );

            Ok((view, content_layer))
        }
    }

    /// Create a generic transparent UIView container.
    #[cfg(target_os = "ios")]
    unsafe fn create_generic_view(frame: ObjcCGRect) -> Result<*mut AnyObject, String> {
        let uiview_class = class!(UIView);
        let view: *mut AnyObject = msg_send![uiview_class, alloc];
        let view: *mut AnyObject = msg_send![view, initWithFrame: frame];
        if view.is_null() {
            return Err("Failed to create UIView".into());
        }
        let clear_color: *mut AnyObject = msg_send![class!(UIColor), clearColor];
        let _: () = msg_send![view, setBackgroundColor: clear_color];
        Ok(view)
    }

    /// Create a UIView with an AVPlayerLayer for video playback; returns the
    /// view and the layer (null without a known `player_id`).
    #[cfg(target_os = "ios")]
    unsafe fn create_video_player_view(
        frame: ObjcCGRect,
        params: &PlatformViewParams,
    ) -> Result<(*mut AnyObject, *mut AnyObject), String> {
        // Create a container UIView
        let uiview_class = class!(UIView);
        let view: *mut AnyObject = msg_send![uiview_class, alloc];
        let view: *mut AnyObject = msg_send![view, initWithFrame: frame];
        if view.is_null() {
            return Err("Failed to create UIView for video_player".into());
        }

        let black_color: *mut AnyObject = msg_send![class!(UIColor), blackColor];
        let _: () = msg_send![view, setBackgroundColor: black_color];

        #[allow(unused_mut)]
        let mut content_layer: *mut AnyObject = std::ptr::null_mut();
        // If a player_id is provided, try to get the AVPlayer and create AVPlayerLayer
        #[cfg(not(feature = "video_player"))]
        let _ = params;
        #[cfg(feature = "video_player")]
        if let Some(player_id_str) = params.creation_params.get("player_id") {
            if let Ok(player_id) = player_id_str.parse::<u32>() {
                // Get AVPlayer from the video_player package's PLAYERS map
                if let Some(player_ptr) = crate::packages::video_player::ios_get_player(player_id) {
                    let player_layer: *mut AnyObject =
                        msg_send![class!(AVPlayerLayer), playerLayerWithPlayer: player_ptr];
                    if !player_layer.is_null() {
                        // Set video gravity to aspect fit
                        let gravity = Self::make_nsstring("AVLayerVideoGravityResizeAspect");
                        let _: () = msg_send![player_layer, setVideoGravity: gravity];
                        let view_layer: *mut AnyObject = msg_send![view, layer];
                        let _: () = msg_send![view_layer, addSublayer: player_layer];
                        content_layer = player_layer;
                    }
                }
            }
        }

        Ok((view, content_layer))
    }

    /// Create a WKWebView.
    #[cfg(target_os = "ios")]
    unsafe fn create_webview_view(
        frame: ObjcCGRect,
        params: &PlatformViewParams,
    ) -> Result<*mut AnyObject, String> {
        let config: *mut AnyObject = msg_send![class!(WKWebViewConfiguration), alloc];
        let config: *mut AnyObject = msg_send![config, init];
        if config.is_null() {
            return Err("Failed to create WKWebViewConfiguration".into());
        }

        let js_enabled = params
            .creation_params
            .get("javascript_enabled")
            .map(|v| v == "true")
            .unwrap_or(true);

        let prefs: *mut AnyObject = msg_send![config, preferences];
        if !prefs.is_null() {
            let _: () = msg_send![prefs, setJavaScriptEnabled: js_enabled];
        }

        let webview: *mut AnyObject = msg_send![class!(WKWebView), alloc];
        let webview: *mut AnyObject =
            msg_send![webview, initWithFrame: frame, configuration: config];
        if webview.is_null() {
            return Err("Failed to create WKWebView".into());
        }

        // Load URL or HTML if provided
        if let Some(url) = params.creation_params.get("url") {
            if !url.is_empty() {
                let ns_url_str = Self::make_nsstring(url);
                let nsurl: *mut AnyObject = msg_send![class!(NSURL), URLWithString: ns_url_str];
                if !nsurl.is_null() {
                    let request: *mut AnyObject =
                        msg_send![class!(NSURLRequest), requestWithURL: nsurl];
                    let _: *mut AnyObject = msg_send![webview, loadRequest: request];
                }
            }
        } else if let Some(html) = params.creation_params.get("html") {
            if !html.is_empty() {
                let ns_html = Self::make_nsstring(html);
                let base_url: *mut AnyObject = std::ptr::null_mut();
                let _: *mut AnyObject =
                    msg_send![webview, loadHTMLString: ns_html, baseURL: base_url];
            }
        }

        Ok(webview)
    }

    /// Create a UIView with AVCaptureVideoPreviewLayer for camera preview;
    /// returns the view and the layer (null without a known `session_id`).
    #[cfg(target_os = "ios")]
    unsafe fn create_camera_preview_view(
        frame: ObjcCGRect,
        params: &PlatformViewParams,
    ) -> Result<(*mut AnyObject, *mut AnyObject), String> {
        let uiview_class = class!(UIView);
        let view: *mut AnyObject = msg_send![uiview_class, alloc];
        let view: *mut AnyObject = msg_send![view, initWithFrame: frame];
        if view.is_null() {
            return Err("Failed to create UIView for camera_preview".into());
        }

        let black_color: *mut AnyObject = msg_send![class!(UIColor), blackColor];
        let _: () = msg_send![view, setBackgroundColor: black_color];

        #[allow(unused_mut)]
        let mut content_layer: *mut AnyObject = std::ptr::null_mut();
        // If a session_id is provided, try to get the AVCaptureSession and create preview layer
        #[cfg(not(feature = "camera"))]
        let _ = params;
        #[cfg(feature = "camera")]
        if let Some(session_id_str) = params.creation_params.get("session_id") {
            if let Ok(session_id) = session_id_str.parse::<usize>() {
                if let Some(session_ptr) = crate::packages::camera::ios_get_session(session_id) {
                    let layer: *mut AnyObject =
                        msg_send![class!(AVCaptureVideoPreviewLayer), alloc];
                    let layer: *mut AnyObject = msg_send![layer, initWithSession: session_ptr];
                    if !layer.is_null() {
                        let gravity = Self::make_nsstring("AVLayerVideoGravityResizeAspectFill");
                        let _: () = msg_send![layer, setVideoGravity: gravity];
                        let view_layer: *mut AnyObject = msg_send![view, layer];
                        let _: () = msg_send![view_layer, addSublayer: layer];
                        content_layer = layer;
                    }
                }
            }
        }

        Ok((view, content_layer))
    }

    #[cfg(target_os = "ios")]
    unsafe fn make_nsstring(s: &str) -> *mut AnyObject {
        crate::ios::util::nsstring(s)
    }

    /// Returns the raw pointer to the underlying `UIView`.
    #[cfg(target_os = "ios")]
    pub fn native_view_ptr(&self) -> *mut AnyObject {
        *self.native_view.lock().unwrap()
    }

    /// Insert this view into the GPUI window's view hierarchy.
    ///
    /// Adds the UIView as a subview of the last GPUI window's Metal view,
    /// which is also its view controller's view, so the native view sits on
    /// top of everything GPUI draws. Main thread only. The factory calls it
    /// on creation; later calls are no-ops.
    #[cfg(target_os = "ios")]
    pub fn insert_into_window(&self) -> Result<(), String> {
        // Guard against double-insertion.
        if self.inserted.swap(true, Ordering::Relaxed) {
            return Ok(());
        }

        let native_view = *self.native_view.lock().unwrap();
        if native_view.is_null() {
            self.inserted.store(false, Ordering::Relaxed);
            return Err("View is null (disposed?)".to_string());
        }

        unsafe {
            if let Some(wrapper) = super::ffi::IOS_WINDOW_LIST.get() {
                let windows = &*wrapper.0.get();
                if let Some(&window_ptr) = windows.last() {
                    if !window_ptr.is_null() {
                        let window = &*window_ptr;
                        let metal_view = window.metal_view_ptr();
                        if !metal_view.is_null() {
                            let _: () = msg_send![metal_view, addSubview: native_view];
                            log::info!(
                                "IosPlatformView: inserted view {} into window hierarchy",
                                self.id
                            );
                            return Ok(());
                        }
                    }
                }
            }
        }
        self.inserted.store(false, Ordering::Relaxed);
        Err("No GPUI window available to host platform view".to_string())
    }

    /// Update the native view's frame.
    #[cfg(target_os = "ios")]
    fn update_native_frame(&self, bounds: &PlatformViewBounds) {
        let view = *self.native_view.lock().unwrap();
        if view.is_null() {
            return;
        }
        unsafe {
            let _: () = msg_send![view, setFrame: ObjcCGRect::from(*bounds)];
        }
        self.frame_content_layer(bounds);
    }

    /// Fill the view with its content layer, if it has one.
    ///
    /// A sublayer does not autoresize with its view on iOS, and the layer is
    /// in the view's coordinates, so it gets the view-local rect. The
    /// layer is not a view's backing layer, so a frame change would animate
    /// implicitly; the transaction turns that off.
    #[cfg(target_os = "ios")]
    fn frame_content_layer(&self, bounds: &PlatformViewBounds) {
        if self.content_layer.is_null() {
            return;
        }
        let local = ObjcCGRect {
            x: 0.0,
            y: 0.0,
            ..ObjcCGRect::from(*bounds)
        };
        unsafe {
            let _: () = msg_send![class!(CATransaction), begin];
            let _: () = msg_send![class!(CATransaction), setDisableActions: true];
            let _: () = msg_send![self.content_layer, setFrame: local];
            let _: () = msg_send![class!(CATransaction), commit];
        }
    }
}

impl PlatformView for IosPlatformView {
    fn id(&self) -> PlatformViewId {
        self.id
    }

    fn view_type(&self) -> &str {
        &self.view_type
    }

    fn set_bounds(&self, bounds: PlatformViewBounds) {
        if self.disposed.load(Ordering::Relaxed) {
            return;
        }
        *self.bounds.lock().unwrap() = bounds;
        #[cfg(target_os = "ios")]
        self.update_native_frame(&bounds);
    }

    fn set_visible(&self, visible: bool) {
        if self.disposed.load(Ordering::Relaxed) {
            return;
        }
        #[cfg(target_os = "ios")]
        {
            let view = *self.native_view.lock().unwrap();
            if !view.is_null() {
                unsafe {
                    let _: () = msg_send![view, setHidden: !visible];
                }
            }
        }
        #[cfg(not(target_os = "ios"))]
        {
            let _ = visible;
        }
    }

    fn set_z_index(&self, z_index: i32) {
        if self.disposed.load(Ordering::Relaxed) {
            return;
        }
        #[cfg(target_os = "ios")]
        {
            let view = *self.native_view.lock().unwrap();
            if !view.is_null() {
                unsafe {
                    let layer: *mut AnyObject = msg_send![view, layer];
                    if !layer.is_null() {
                        let z = z_index as f64;
                        let _: () = msg_send![layer, setZPosition: z];
                    }
                }
            }
        }
        #[cfg(not(target_os = "ios"))]
        {
            let _ = z_index;
        }
    }

    fn dispose(&self) {
        if self.disposed.swap(true, Ordering::Relaxed) {
            return;
        }
        #[cfg(target_os = "ios")]
        {
            let view = *self.native_view.lock().unwrap();
            if !view.is_null() {
                unsafe {
                    // Remove from superview if it was added to one.
                    let _: () = msg_send![view, removeFromSuperview];
                }
            }
        }
        log::info!("IosPlatformView: disposed view {}", self.id);
    }

    fn is_disposed(&self) -> bool {
        self.disposed.load(Ordering::Relaxed)
    }
}

/// iOS platform view factory.
pub struct IosPlatformViewFactory {
    view_type: String,
}

impl IosPlatformViewFactory {
    pub fn new(view_type: &str) -> Self {
        Self {
            view_type: view_type.to_string(),
        }
    }
}

impl PlatformViewFactory for IosPlatformViewFactory {
    fn create(&self, params: &PlatformViewParams) -> Result<Box<dyn PlatformView>, String> {
        #[cfg(target_os = "ios")]
        {
            super::util::ensure_main_thread("PlatformViewFactory::create")?;
            let view = IosPlatformView::new(&self.view_type, params)?;
            view.insert_into_window()?;
            Ok(Box::new(view))
        }
        #[cfg(not(target_os = "ios"))]
        {
            let _ = params;
            Err("iOS platform views are only available on iOS".to_string())
        }
    }

    fn view_type(&self) -> &str {
        &self.view_type
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // libtest runs each test on a spawned thread, never the main one.
    #[test]
    fn factory_refuses_to_create_off_the_main_thread() {
        let factory = IosPlatformViewFactory::new("generic");
        let error = factory
            .create(&PlatformViewParams::default())
            .err()
            .expect("creation off the main thread must fail");
        assert!(error.contains("main thread"), "{error}");
    }
}
