use crate::ios::util::nsstring;
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, AnyProtocol, ClassBuilder, Sel};
use objc2::{class, msg_send, sel};
use std::ffi::c_void;
use std::sync::OnceLock;

// Hosts that link the Rust static library themselves must also pass
// `-framework LinkPresentation`; without it the title is silently dropped.
#[link(name = "LinkPresentation", kind = "framework")]
extern "C" {}

pub fn share_text(text: &str, subject: Option<&str>, title: Option<&str>) -> Result<(), String> {
    unsafe {
        let item = if subject.is_none() && title.is_none() {
            // A plain string: UIKit renders its own text preview in the sheet
            // header, which an item source without link metadata would lose.
            Retained::retain(nsstring(text)).ok_or("Failed to create NSString")?
        } else {
            new_item_source(text, subject, title)?
        };
        present_share_sheet(&item)
    }
}

// ── UIActivityItemSource ────────────────────────────────────────────────────

/// What the item source hands to UIKit. All three are owned (+1) `NSString`s.
struct ItemSource {
    text: Retained<AnyObject>,
    /// Empty when there is no subject: UIKit reads it as the Mail subject.
    subject: Retained<AnyObject>,
    /// Becomes the `LPLinkMetadata` title in the sheet header; the text itself
    /// when absent, so that the header is not left blank.
    title: Option<Retained<AnyObject>>,
}

const STATE_IVAR: &std::ffi::CStr = c"gpui_share_state";

fn item_source_class() -> &'static AnyClass {
    static CLASS: OnceLock<&'static AnyClass> = OnceLock::new();
    CLASS.get_or_init(|| {
        let mut builder = ClassBuilder::new(c"GpuiShareItemSource", class!(NSObject)).unwrap();
        if let Some(protocol) = AnyProtocol::get(c"UIActivityItemSource") {
            builder.add_protocol(protocol);
        }
        builder.add_ivar::<*mut c_void>(STATE_IVAR);
        unsafe {
            builder.add_method(
                sel!(activityViewControllerPlaceholderItem:),
                placeholder_item
                    as unsafe extern "C" fn(*mut AnyObject, Sel, *mut AnyObject) -> *mut AnyObject,
            );
            builder.add_method(
                sel!(activityViewController:itemForActivityType:),
                item_for_activity_type
                    as unsafe extern "C" fn(
                        *mut AnyObject,
                        Sel,
                        *mut AnyObject,
                        *mut AnyObject,
                    ) -> *mut AnyObject,
            );
            builder.add_method(
                sel!(activityViewController:subjectForActivityType:),
                subject_for_activity_type
                    as unsafe extern "C" fn(
                        *mut AnyObject,
                        Sel,
                        *mut AnyObject,
                        *mut AnyObject,
                    ) -> *mut AnyObject,
            );
            builder.add_method(
                sel!(activityViewControllerLinkMetadata:),
                link_metadata
                    as unsafe extern "C" fn(*mut AnyObject, Sel, *mut AnyObject) -> *mut AnyObject,
            );
            builder.add_method(
                sel!(dealloc),
                dealloc as unsafe extern "C" fn(*mut AnyObject, Sel),
            );
        }
        builder.register()
    })
}

unsafe fn state_slot(this: *mut AnyObject) -> *mut *mut c_void {
    let object = &*this;
    object
        .class()
        .instance_variable(STATE_IVAR)
        .unwrap()
        .load_ptr(object)
}

unsafe fn state<'a>(this: *mut AnyObject) -> &'a ItemSource {
    &*(*state_slot(this)).cast::<ItemSource>()
}

unsafe extern "C" fn placeholder_item(
    this: *mut AnyObject,
    _: Sel,
    _controller: *mut AnyObject,
) -> *mut AnyObject {
    Retained::as_ptr(&state(this).text).cast_mut()
}

unsafe extern "C" fn item_for_activity_type(
    this: *mut AnyObject,
    _: Sel,
    _controller: *mut AnyObject,
    _activity_type: *mut AnyObject,
) -> *mut AnyObject {
    Retained::as_ptr(&state(this).text).cast_mut()
}

unsafe extern "C" fn subject_for_activity_type(
    this: *mut AnyObject,
    _: Sel,
    _controller: *mut AnyObject,
    _activity_type: *mut AnyObject,
) -> *mut AnyObject {
    Retained::as_ptr(&state(this).subject).cast_mut()
}

/// iOS 13+. Supplies the sheet header, which UIKit only derives for plain strings.
unsafe extern "C" fn link_metadata(
    this: *mut AnyObject,
    _: Sel,
    _controller: *mut AnyObject,
) -> *mut AnyObject {
    let state = state(this);
    let title = state.title.as_ref().unwrap_or(&state.text);
    // Absent when the host app did not link LinkPresentation.
    let Some(class) = AnyClass::get(c"LPLinkMetadata") else {
        return std::ptr::null_mut();
    };
    let metadata: *mut AnyObject = msg_send![class, alloc];
    let metadata: *mut AnyObject = msg_send![metadata, init];
    if metadata.is_null() {
        return std::ptr::null_mut();
    }
    let _: () = msg_send![metadata, setTitle: Retained::as_ptr(title)];
    // The caller expects a +0 (autoreleased) return value.
    msg_send![metadata, autorelease]
}

unsafe extern "C" fn dealloc(this: *mut AnyObject, _: Sel) {
    let slot = state_slot(this);
    let state = std::mem::replace(&mut *slot, std::ptr::null_mut());
    if !state.is_null() {
        drop(Box::from_raw(state.cast::<ItemSource>()));
    }
    let _: () = msg_send![super(this, class!(NSObject)), dealloc];
}

/// Build the item source, which owns copies of the strings.
unsafe fn new_item_source(
    text: &str,
    subject: Option<&str>,
    title: Option<&str>,
) -> Result<Retained<AnyObject>, String> {
    // `nsstring` returns an autoreleased NSString; take our own +1 on it.
    let ns = |s: &str| {
        Retained::retain(nsstring(s)).ok_or_else(|| String::from("Failed to create NSString"))
    };
    let state = Box::new(ItemSource {
        text: ns(text)?,
        subject: ns(subject.unwrap_or(""))?,
        title: title.map(ns).transpose()?,
    });

    let source: *mut AnyObject = msg_send![item_source_class(), alloc];
    let source: *mut AnyObject = msg_send![source, init];
    // `init` returned +1; `Retained` now releases it, and `dealloc` frees `state`.
    let source = Retained::from_raw(source).ok_or("Failed to create share item source")?;
    *state_slot(Retained::as_ptr(&source).cast_mut()) = Box::into_raw(state).cast();
    Ok(source)
}

// ── Presentation ────────────────────────────────────────────────────────────

unsafe fn present_share_sheet(source: &Retained<AnyObject>) -> Result<(), String> {
    // NSArray *items = @[source];
    let items: *mut AnyObject =
        msg_send![class!(NSArray), arrayWithObject: Retained::as_ptr(source)];
    if items.is_null() {
        return Err("Failed to create NSArray".into());
    }

    // UIActivityViewController *vc = [[UIActivityViewController alloc]
    //     initWithActivityItems:items applicationActivities:nil];
    let vc: *mut AnyObject = msg_send![class!(UIActivityViewController), alloc];
    let nil: *mut AnyObject = std::ptr::null_mut();
    let vc: *mut AnyObject = msg_send![vc,
        initWithActivityItems: items,
        applicationActivities: nil
    ];
    // The +1 from alloc/init is released when `vc` drops: presenting retains it,
    // and the controller in turn retains `items` (so the item source).
    let vc = Retained::from_raw(vc).ok_or("Failed to create UIActivityViewController")?;

    // Get the root view controller to present from.
    let app: *mut AnyObject = msg_send![class!(UIApplication), sharedApplication];
    let key_window: *mut AnyObject = msg_send![app, keyWindow];
    if key_window.is_null() {
        return Err("No key window available".into());
    }
    let root_vc: *mut AnyObject = msg_send![key_window, rootViewController];
    if root_vc.is_null() {
        return Err("No root view controller".into());
    }

    // [rootVC presentViewController:vc animated:YES completion:nil];
    let _: () = msg_send![root_vc,
        presentViewController: Retained::as_ptr(&vc),
        animated: true,
        completion: nil
    ];

    Ok(())
}
