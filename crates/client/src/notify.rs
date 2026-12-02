//! The desktop's notifications as the Mac's own (`feature::NOTIFY`), so an agent finishing
//! on the desktop is seen with the viewer hidden or in another Space.
//!
//! - Not while the viewer is the focused window: the desktop is in front of the user then.
//! - In Glidecast.app (a bundle with an identifier) through UNUserNotificationCenter: macOS
//!   asks once to allow them; a click brings the viewer to the front and has niri focus the
//!   window the notification came from (when the server could tell). Run as a plain binary
//!   (no bundle, which UNUserNotificationCenter needs) through `osascript`'s `display
//!   notification`: shown, but a click does nothing of ours.
//! - Urgency: low is passive (no sound), normal and critical make a sound.
//!
//! GLIDECAST_NOTIFY=0 turns them off (they aren't asked for).

// Elsewhere nothing shows them (yet): the note's fields and the identifiers go unused.
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use std::sync::atomic::{AtomicBool, Ordering};

/// The viewer's window has the keyboard focus.
pub static FOCUSED: AtomicBool = AtomicBool::new(false);

/// Whether to ask the server for notifications.
pub fn wanted() -> bool {
    cfg!(target_os = "macos") && std::env::var_os("GLIDECAST_NOTIFY").is_none_or(|v| v != "0")
}

/// A notification from the desktop.
pub struct Note {
    pub app: String,
    pub summary: String,
    pub body: String,
    pub urgency: u8,
    /// niri's window id (0: not known).
    pub window: u64,
    /// PNG (empty: none).
    pub icon: Vec<u8>,
}

/// Show it, unless the viewer is in front. From any thread.
pub fn post(n: Note) {
    if FOCUSED.load(Ordering::Relaxed) {
        return;
    }
    #[cfg(target_os = "macos")]
    mac::post(n);
    #[cfg(not(target_os = "macos"))]
    let _ = n;
}

/// Set up, on the main thread before the event loop runs: `on_click` gets the niri window of
/// a notification clicked (0: none known).
pub fn init(on_click: impl Fn(u64) + Send + Sync + 'static) {
    #[cfg(target_os = "macos")]
    if wanted() {
        mac::init(Box::new(on_click));
    }
    #[cfg(not(target_os = "macos"))]
    let _ = on_click;
}

/// `--notify-test`: one notification, to see that they show (and, the first time in
/// Glidecast.app, to be asked to allow them).
pub fn test() {
    init(|_| {});
    std::thread::sleep(std::time::Duration::from_secs(1));
    post(Note {
        app: "glidecast".into(),
        summary: "glidecast test notification".into(),
        body: "The desktop's notifications will show like this.".into(),
        urgency: 1,
        window: 0,
        icon: Vec::new(),
    });
    std::thread::sleep(std::time::Duration::from_secs(3));
}

/// A request's identifier: unique, with the window in it for the click.
fn identifier(seq: u64, window: u64) -> String {
    format!("glidecast.{seq}.w{window}")
}

/// The window an identifier names (0: none).
fn window_of(identifier: &str) -> u64 {
    identifier
        .rsplit_once(".w")
        .and_then(|(_, w)| w.parse().ok())
        .unwrap_or(0)
}

#[cfg(target_os = "macos")]
mod mac {
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicU64, Ordering};

    use block2::RcBlock;
    use objc2::rc::Retained;
    use objc2::runtime::{Bool, NSObjectProtocol, ProtocolObject};
    use objc2::{AllocAnyThread, define_class, msg_send};
    use objc2_foundation::{NSBundle, NSError, NSObject, NSString, NSURL};
    use objc2_user_notifications::{
        UNAuthorizationOptions, UNMutableNotificationContent, UNNotification,
        UNNotificationAttachment, UNNotificationInterruptionLevel,
        UNNotificationPresentationOptions, UNNotificationRequest, UNNotificationResponse,
        UNNotificationSound, UNUserNotificationCenter, UNUserNotificationCenterDelegate,
    };

    use super::Note;

    type OnClick = Box<dyn Fn(u64) + Send + Sync>;
    static ON_CLICK: OnceLock<OnClick> = OnceLock::new();
    /// UNUserNotificationCenter can be used: we run as a bundle with an identifier.
    static BUNDLED: OnceLock<bool> = OnceLock::new();
    static SEQ: AtomicU64 = AtomicU64::new(0);
    /// macOS said no to UNUserNotificationCenter: osascript instead.
    static DENIED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    define_class!(
        // SAFETY: NSObject has no subclassing requirements; Delegate has no Drop.
        #[unsafe(super(NSObject))]
        #[name = "GlidecastNotificationDelegate"]
        struct Delegate;

        unsafe impl NSObjectProtocol for Delegate {}

        unsafe impl UNUserNotificationCenterDelegate for Delegate {
            // Shown even while glidecast is the active app, unless its window has the focus.
            #[unsafe(method(userNotificationCenter:willPresentNotification:withCompletionHandler:))]
            fn will_present(
                &self,
                _center: &UNUserNotificationCenter,
                _n: &UNNotification,
                done: &block2::DynBlock<dyn Fn(UNNotificationPresentationOptions)>,
            ) {
                let show = if super::FOCUSED.load(Ordering::Relaxed) {
                    UNNotificationPresentationOptions::empty()
                } else {
                    UNNotificationPresentationOptions::Banner
                        | UNNotificationPresentationOptions::List
                        | UNNotificationPresentationOptions::Sound
                };
                done.call((show,));
            }

            #[unsafe(method(userNotificationCenter:didReceiveNotificationResponse:withCompletionHandler:))]
            fn did_receive(
                &self,
                _center: &UNUserNotificationCenter,
                response: &UNNotificationResponse,
                done: &block2::DynBlock<dyn Fn()>,
            ) {
                let id = response.notification().request().identifier().to_string();
                if let Some(f) = ON_CLICK.get() {
                    f(super::window_of(&id));
                }
                done.call(());
            }
        }
    );

    fn bundled() -> bool {
        *BUNDLED.get_or_init(|| NSBundle::mainBundle().bundleIdentifier().is_some())
    }

    pub fn init(on_click: OnClick) {
        let _ = ON_CLICK.set(on_click);
        if !bundled() {
            return;
        }
        let center = UNUserNotificationCenter::currentNotificationCenter();
        let delegate: Retained<Delegate> = unsafe { msg_send![Delegate::alloc(), init] };
        center.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
        std::mem::forget(delegate); // the center holds it weakly; it lives as long as we do
        let asked = RcBlock::new(|ok: Bool, _e: *mut NSError| {
            if !ok.as_bool() {
                DENIED.store(true, Ordering::Relaxed);
                eprintln!(
                    "glidecast: notifications not allowed (System Settings › Notifications › Glidecast); through osascript"
                );
            }
        });
        center.requestAuthorizationWithOptions_completionHandler(
            UNAuthorizationOptions::Alert | UNAuthorizationOptions::Sound,
            &asked,
        );
    }

    pub fn post(n: Note) {
        if bundled() && !DENIED.load(Ordering::Relaxed) {
            post_bundled(n);
        } else {
            post_osascript(&n);
        }
    }

    fn post_bundled(n: Note) {
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let c = UNMutableNotificationContent::new();
        c.setTitle(&NSString::from_str(if n.summary.is_empty() {
            &n.app
        } else {
            &n.summary
        }));
        if !n.summary.is_empty() && !n.app.is_empty() {
            c.setSubtitle(&NSString::from_str(&n.app));
        }
        c.setBody(&NSString::from_str(&n.body));
        c.setThreadIdentifier(&NSString::from_str(&n.app));
        if n.urgency == 0 {
            c.setInterruptionLevel(UNNotificationInterruptionLevel::Passive);
        } else {
            c.setSound(Some(&UNNotificationSound::defaultSound()));
            if n.urgency >= 2 {
                c.setInterruptionLevel(UNNotificationInterruptionLevel::TimeSensitive);
            }
        }
        if let Some(a) = attachment(seq, &n.icon) {
            c.setAttachments(&objc2_foundation::NSArray::from_retained_slice(&[a]));
        }
        let id = NSString::from_str(&super::identifier(seq, n.window));
        let req = UNNotificationRequest::requestWithIdentifier_content_trigger(&id, &c, None);
        // Not allowed (denied, or macOS won't ask: an app it doesn't know as launched, a
        // signature it dislikes): shown through osascript instead, without the click.
        let added = RcBlock::new(move |e: *mut NSError| {
            if let Some(e) = unsafe { e.as_ref() } {
                eprintln!(
                    "glidecast: notification: {}; through osascript",
                    e.localizedDescription()
                );
                post_osascript(&n);
            }
        });
        UNUserNotificationCenter::currentNotificationCenter()
            .addNotificationRequest_withCompletionHandler(&req, Some(&added));
    }

    /// The icon as an attachment: a PNG file the system moves into its own store.
    fn attachment(seq: u64, png: &[u8]) -> Option<Retained<UNNotificationAttachment>> {
        if png.is_empty() {
            return None;
        }
        let path = std::env::temp_dir().join(format!("glidecast-icon-{seq}.png"));
        std::fs::write(&path, png).ok()?;
        let url = NSURL::fileURLWithPath(&NSString::from_str(path.to_str()?));
        let a = unsafe {
            UNNotificationAttachment::attachmentWithIdentifier_URL_options_error(
                &NSString::from_str("icon"),
                &url,
                None,
            )
        };
        if a.is_err() {
            let _ = std::fs::remove_file(&path);
        }
        a.ok()
    }

    /// Unbundled: `display notification`, the strings as arguments (no quoting to get wrong).
    fn post_osascript(n: &Note) {
        let child = std::process::Command::new("/usr/bin/osascript")
            .args([
                "-e",
                "on run argv",
                "-e",
                "display notification (item 3 of argv) with title (item 1 of argv) subtitle (item 2 of argv)",
                "-e",
                "end run",
                &n.summary,
                &n.app,
                &n.body,
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
        if let Ok(mut c) = child {
            std::thread::spawn(move || c.wait());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_window_rides_in_the_identifier() {
        assert_eq!(window_of(&identifier(7, 42)), 42);
        assert_eq!(window_of(&identifier(8, 0)), 0);
        assert_eq!(window_of("something else"), 0);
    }
}
