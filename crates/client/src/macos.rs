//! The Mac's own bits, where winit has no API.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use glidecast_proto::Rect;
use objc2::rc::Retained;
use objc2::runtime::NSObjectProtocol;
use objc2::{AllocAnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, sel};
use objc2_app_kit::{NSApplication, NSMenu, NSMenuItem, NSScreen, NSView};
use objc2_foundation::{NSObject, NSRunLoop, NSRunLoopCommonModes, ns_string};
use objc2_quartz_core::{CADisplayLink, CAFrameRateRange};

/// A menu with nothing on ⌘: those keys belong to niri (they go to the desktop as Super).
/// winit's default menu (built with `with_default_menu(false)` off) would take ⌘Q, ⌘H, ⌘W.
pub fn install_menu() {
    let mtm = MainThreadMarker::new().expect("on the main thread");
    let quit = unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(
            NSMenuItem::alloc(mtm),
            ns_string!("Quit glidecast (⌃⌥Q)"),
            Some(sel!(terminate:)),
            ns_string!(""),
        )
    };
    let app_menu = NSMenu::new(mtm);
    app_menu.addItem(&quit);
    let app_item = NSMenuItem::new(mtm);
    app_item.setSubmenu(Some(&app_menu));
    let bar = NSMenu::new(mtm);
    bar.addItem(&app_item);
    NSApplication::sharedApplication(mtm).setMainMenu(Some(&bar));
}

/// The main screen minus the menu bar and the Dock, in winit's coordinates: logical pixels
/// from the primary screen's top-left (AppKit's run up from its bottom-left).
pub fn visible_area() -> Option<Rect> {
    let mtm = MainThreadMarker::new()?;
    let vis = NSScreen::mainScreen(mtm)?.visibleFrame();
    let primary = NSScreen::screens(mtm).firstObject()?.frame();
    let top = primary.size.height - (vis.origin.y + vis.size.height);
    Some(Rect::new(
        vis.origin.x,
        top,
        vis.size.width,
        vis.size.height,
    ))
}

/// When `drawable` is on the screen, its time (as `stats::now_us`) goes into `glass`.
/// Call before presenting it.
pub fn on_screen(
    drawable: &objc2::runtime::ProtocolObject<dyn objc2_quartz_core::CAMetalDrawable>,
    glass: crate::render::Glass,
) {
    use objc2_metal::MTLDrawable;
    use std::sync::atomic::Ordering;
    let block = block2::RcBlock::new(
        move |d: std::ptr::NonNull<objc2::runtime::ProtocolObject<dyn MTLDrawable>>| {
            // presentedTime is on CACurrentMediaTime's clock; 0 if it never was shown.
            let shown = unsafe { d.as_ref() }.presentedTime();
            if shown > 0.0 {
                let ago = objc2_quartz_core::CACurrentMediaTime() - shown;
                let t = crate::stats::now_us().saturating_sub((ago.max(0.0) * 1e6) as u64);
                glass.store(t.max(1), Ordering::Relaxed);
            }
        },
    );
    unsafe { drawable.addPresentedHandler(&*block as *const _ as *mut _) };
}

/// ProMotion: a display link on the window asking for 120 Hz while something is happening
/// (input going out, pictures coming in), so that the screen is refreshing at its fastest
/// when an answer arrives and a picture presented at once waits at most ~8 ms for scan-out,
/// not 16 ms or more. Paused after a quiet second: an idle viewer doesn't hold the panel at
/// 120 Hz. Nothing is drawn on its ticks; pictures are still drawn the moment they decode.
pub struct Refresh {
    link: Retained<CADisplayLink>,
    tick: Arc<Tick>,
}

#[derive(Default)]
pub struct Tick {
    /// The last activity (`stats::now_us`).
    active: AtomicU64,
    /// The link's period in µs, as last measured: the rate the display runs at for us.
    period_us: AtomicU64,
}

/// How long the link keeps asking for 120 Hz after the last activity.
const QUIET_US: u64 = 1_000_000;

define_class!(
    // SAFETY: NSObject has no subclassing requirements; Ticker has no Drop.
    #[unsafe(super(NSObject))]
    #[name = "GlidecastTicker"]
    #[ivars = Arc<Tick>]
    struct Ticker;

    impl Ticker {
        #[unsafe(method(tick:))]
        fn tick(&self, link: &CADisplayLink) {
            let t = self.ivars();
            let period = link.targetTimestamp() - link.timestamp();
            if period > 0.0 {
                t.period_us.store((period * 1e6) as u64, Ordering::Relaxed);
            }
            let quiet = crate::stats::now_us().saturating_sub(t.active.load(Ordering::Relaxed));
            if quiet > QUIET_US {
                link.setPaused(true);
            }
        }
    }
);

impl Refresh {
    /// For `window`'s view; None before macOS 14 or without a view.
    pub fn new(window: &winit::window::Window) -> Option<Refresh> {
        use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
        let RawWindowHandle::AppKit(h) = window.window_handle().ok()?.as_raw() else {
            return None;
        };
        let view: &NSView = unsafe { h.ns_view.cast().as_ref() };
        if !view.respondsToSelector(sel!(displayLinkWithTarget:selector:)) {
            return None;
        }
        let tick = Arc::new(Tick::default());
        let target: Retained<Ticker> = {
            let t = Ticker::alloc().set_ivars(tick.clone());
            unsafe { objc2::msg_send![super(t), init] }
        };
        let link = unsafe { view.displayLinkWithTarget_selector(&target, sel!(tick:)) };
        link.setPreferredFrameRateRange(CAFrameRateRange {
            minimum: 80.0,
            maximum: 120.0,
            preferred: 120.0,
        });
        link.setPaused(true);
        unsafe { link.addToRunLoop_forMode(&NSRunLoop::mainRunLoop(), NSRunLoopCommonModes) };
        Some(Refresh { link, tick })
    }

    /// Something happened: ask for 120 Hz (again) for the next second.
    pub fn wake(&self) {
        self.tick
            .active
            .store(crate::stats::now_us(), Ordering::Relaxed);
        if self.link.isPaused() {
            self.link.setPaused(false);
        }
    }

    /// The display's refresh rate while the link runs, as measured.
    pub fn hz(&self) -> Option<f64> {
        let p = self.tick.period_us.load(Ordering::Relaxed);
        (p > 0).then(|| 1e6 / p as f64)
    }
}

impl Drop for Refresh {
    fn drop(&mut self) {
        self.link.invalidate();
    }
}

/// Fully transparent and click-through, but still on screen as far as the compositor goes
/// (frames are presented and timed as usual): `--bench`'s window, so it can't be mistaken
/// for the viewer or catch the user's clicks.
pub fn invisible(window: &winit::window::Window) {
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let Ok(h) = window.window_handle() else {
        return;
    };
    let RawWindowHandle::AppKit(h) = h.as_raw() else {
        return;
    };
    let view: &NSView = unsafe { h.ns_view.cast().as_ref() };
    if let Some(w) = view.window() {
        w.setAlphaValue(0.0);
        w.setIgnoresMouseEvents(true);
    }
}

/// The main screen's highest refresh rate (120 on ProMotion).
pub fn max_fps() -> Option<u16> {
    let mtm = MainThreadMarker::new()?;
    let n = NSScreen::mainScreen(mtm)?.maximumFramesPerSecond();
    u16::try_from(n).ok().filter(|&n| n > 0)
}

/// The clipboard over glidecast: the general pasteboard, polled (its change count) by the
/// network thread. What we set ourselves, and what was there before we connected, isn't
/// sent; a copy made while the connection was down goes when it is back.
struct Pasteboard {
    /// The change count last looked at.
    seen: isize,
    /// The last value either way (never sent back).
    last: Option<(String, Vec<u8>)>,
}

static PASTEBOARD: std::sync::Mutex<Option<Pasteboard>> = std::sync::Mutex::new(None);

const TEXT: &str = "text/plain;charset=utf-8";
const PNG: &str = "image/png";

/// The general pasteboard, or GLIDECAST_PASTEBOARD's named one (tests: the user's own
/// clipboard is left alone).
fn board() -> Retained<objc2_app_kit::NSPasteboard> {
    match std::env::var("GLIDECAST_PASTEBOARD") {
        Ok(name) => objc2_app_kit::NSPasteboard::pasteboardWithName(
            &objc2_foundation::NSString::from_str(&name),
        ),
        Err(_) => objc2_app_kit::NSPasteboard::generalPasteboard(),
    }
}

/// A copy made since the last look (text, else a PNG image), if there is a new one.
pub fn pasteboard_poll() -> Option<(String, Vec<u8>)> {
    use objc2_app_kit::{NSPasteboardTypePNG, NSPasteboardTypeString};
    let pb = board();
    let count = pb.changeCount();
    let mut guard = PASTEBOARD.lock().unwrap();
    let Some(state) = guard.as_mut() else {
        // The first look: what is there was not copied for the desktop.
        *guard = Some(Pasteboard {
            seen: count,
            last: None,
        });
        return None;
    };
    if count == state.seen {
        return None;
    }
    state.seen = count;
    let clip = unsafe {
        if let Some(s) = pb.stringForType(NSPasteboardTypeString) {
            Some((TEXT.to_string(), s.to_string().into_bytes()))
        } else {
            pb.dataForType(NSPasteboardTypePNG)
                .map(|d| (PNG.to_string(), d.to_vec()))
        }
    }?;
    if clip.1.is_empty() || state.last.as_ref() == Some(&clip) {
        return None;
    }
    state.last = Some(clip.clone());
    Some(clip)
}

/// The desktop copied: the pasteboard holds that now (and it isn't sent back).
pub fn pasteboard_set(mime: &str, data: &[u8]) {
    use objc2_app_kit::{NSPasteboardTypePNG, NSPasteboardTypeString};
    let clip = (mime.to_string(), data.to_vec());
    let mut guard = PASTEBOARD.lock().unwrap();
    if guard
        .as_ref()
        .is_some_and(|s| s.last.as_ref() == Some(&clip))
    {
        return;
    }
    let pb = board();
    unsafe {
        pb.clearContents();
        if mime == PNG {
            let d = objc2_foundation::NSData::with_bytes(data);
            pb.setData_forType(Some(&d), NSPasteboardTypePNG);
        } else {
            let s = objc2_foundation::NSString::from_str(&String::from_utf8_lossy(data));
            pb.setString_forType(&s, NSPasteboardTypeString);
        }
    }
    *guard = Some(Pasteboard {
        seen: pb.changeCount(),
        last: Some(clip),
    });
}

/// Whether macOS calls the network path metered: expensive (cellular, a phone's hotspot) or
/// constrained (Low Data Mode). 0 unknown, 1 no, 2 yes; kept current by Network.framework's
/// path monitor once [`watch_metered`] started it.
static METERED: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

#[link(name = "Network", kind = "framework")]
unsafe extern "C" {
    fn nw_path_monitor_create() -> *mut std::ffi::c_void;
    fn nw_path_monitor_set_update_handler(
        monitor: *mut std::ffi::c_void,
        handler: &block2::Block<dyn Fn(*mut std::ffi::c_void)>,
    );
    fn nw_path_monitor_set_queue(monitor: *mut std::ffi::c_void, queue: *mut std::ffi::c_void);
    fn nw_path_monitor_start(monitor: *mut std::ffi::c_void);
    fn nw_path_is_expensive(path: *mut std::ffi::c_void) -> bool;
    fn nw_path_is_constrained(path: *mut std::ffi::c_void) -> bool;
}

unsafe extern "C" {
    fn dispatch_get_global_queue(identifier: isize, flags: usize) -> *mut std::ffi::c_void;
}

/// Start watching the network path (once; the monitor lives as long as the process).
pub fn watch_metered() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| unsafe {
        let monitor = nw_path_monitor_create();
        if monitor.is_null() {
            return;
        }
        let handler = block2::RcBlock::new(|path: *mut std::ffi::c_void| {
            let metered = nw_path_is_expensive(path) || nw_path_is_constrained(path);
            METERED.store(if metered { 2 } else { 1 }, Ordering::Relaxed);
        });
        nw_path_monitor_set_update_handler(monitor, &handler);
        nw_path_monitor_set_queue(monitor, dispatch_get_global_queue(0, 0));
        nw_path_monitor_start(monitor);
    });
}

/// The network path is metered (see [`METERED`]); None until the monitor has said.
pub fn metered() -> Option<bool> {
    match METERED.load(Ordering::Relaxed) {
        0 => None,
        m => Some(m == 2),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Needs the pasteboard server (not in the Nix build's sandbox):
    /// `cargo test -p glidecast-client pasteboard -- --ignored`.
    #[test]
    #[ignore]
    fn pasteboard_no_echo_and_new_copies() {
        // A private pasteboard, not the user's.
        unsafe { std::env::set_var("GLIDECAST_PASTEBOARD", "glidecast-test") };
        let pb = board();
        let put = |s: &str| unsafe {
            pb.clearContents();
            pb.setString_forType(
                &objc2_foundation::NSString::from_str(s),
                objc2_app_kit::NSPasteboardTypeString,
            );
        };
        put("there before");
        assert_eq!(pasteboard_poll(), None); // the first look sends nothing
        put("copied here");
        assert_eq!(
            pasteboard_poll(),
            Some((TEXT.into(), b"copied here".to_vec()))
        );
        assert_eq!(pasteboard_poll(), None);
        pasteboard_set(TEXT, b"from the desktop");
        assert_eq!(pasteboard_poll(), None); // not sent back
        let got = unsafe { pb.stringForType(objc2_app_kit::NSPasteboardTypeString) };
        assert_eq!(
            got.map(|s| s.to_string()).as_deref(),
            Some("from the desktop")
        );
        put("copied here");
        assert_eq!(
            pasteboard_poll(),
            Some((TEXT.into(), b"copied here".to_vec()))
        );
        pb.clearContents();
    }
}
