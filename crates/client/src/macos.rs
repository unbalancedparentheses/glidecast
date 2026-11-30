//! The Mac's own bits, where winit has no API.

use glidecast_proto::Rect;
use objc2::{MainThreadMarker, MainThreadOnly, sel};
use objc2_app_kit::{NSApplication, NSMenu, NSMenuItem, NSScreen};
use objc2_foundation::ns_string;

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
