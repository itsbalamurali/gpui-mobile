//! Share text, URIs, and files via the platform share sheet.

#[cfg(target_os = "android")]
mod android;
#[cfg(target_os = "ios")]
mod ios;

/// Result of a share action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShareResult {
    /// User completed the share.
    Success,
    /// User dismissed the share sheet.
    Dismissed,
    /// The platform could not determine the result.
    Unavailable,
}

/// Share text content via the platform share sheet.
///
/// `text` — the content to share (can be a message, URL, or any string).
/// `subject` — optional subject line (used by email and some apps).
///
/// The Android chooser is titled "Share" and the iOS sheet has no title of its
/// own; use [`share_text_with_title`] to set the title.
pub fn share_text(text: &str, subject: Option<&str>) -> Result<(), String> {
    #[cfg(target_os = "ios")]
    {
        ios::share_text(text, subject, None)
    }
    #[cfg(target_os = "android")]
    {
        android::share_text(text, subject, Some("Share"))
    }
    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    {
        let _ = (text, subject);
        Err("share is only available on iOS and Android".into())
    }
}

/// Share text content via the platform share sheet, with a title on the sheet.
///
/// `text` and `subject` are as in [`share_text`].
/// `title` — the heading of the share sheet. `None` leaves the platform's
/// default heading (on Android, the system's localized "Share").
///
/// - **Android**: the title is passed to `Intent.createChooser` (shown up to
///   Android 9) and also set as `Intent.EXTRA_TITLE` on the shared intent,
///   which is what the Sharesheet shows from Android 10 on.
/// - **iOS**: the title is the link-preview title in the sheet's header
///   (iOS 13+; ignored on older versions). Apps that link the static library
///   themselves must also link `LinkPresentation.framework`, or the title is
///   dropped.
pub fn share_text_with_title(
    text: &str,
    subject: Option<&str>,
    title: Option<&str>,
) -> Result<(), String> {
    #[cfg(target_os = "ios")]
    {
        ios::share_text(text, subject, title)
    }
    #[cfg(target_os = "android")]
    {
        android::share_text(text, subject, title)
    }
    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    {
        let _ = (text, subject, title);
        Err("share is only available on iOS and Android".into())
    }
}

/// Share a URI via the platform share sheet.
pub fn share_uri(uri: &str) -> Result<(), String> {
    share_text(uri, None)
}
