//! glidecast's client: the niri desktop in a window, fitted and zoomable, with a bar of its
//! workspaces and windows to jump to. For now over VNC: wayvnc on the desktop's localhost,
//! reached through an ssh tunnel (see the README).
//!
//!   glidecast [--port 5901] [--host desktop]
//!     --port  the local end of the tunnel to wayvnc
//!     --host  ssh name of the desktop, for niri's window list and actions
//!   GLIDECAST_DRY=1: watch only; no input reaches the desktop and no niri actions run.

mod app;
mod bar;
mod keys;
#[cfg(target_os = "macos")]
mod macos;
mod niri;
mod render;
mod rfb;
mod zrle;

use std::process::exit;

use winit::event_loop::EventLoop;

const USAGE: &str = "usage: glidecast [--port N] [--host SSH-NAME]";

fn main() {
    let mut port: u16 = 5901;
    let mut host = String::from("desktop");
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match (a.as_str(), args.next()) {
            ("--port", Some(v)) => port = v.parse().unwrap_or_else(|_| usage()),
            ("--host", Some(v)) => host = v,
            _ => usage(),
        }
    }
    let dry = std::env::var_os("GLIDECAST_DRY").is_some_and(|v| !v.is_empty() && v != "0");

    let connection = rfb::connect(port, dry).unwrap_or_else(|e| {
        eprintln!("glidecast: {e}");
        exit(1);
    });

    let mut builder = EventLoop::<app::UserEvent>::with_user_event();
    #[cfg(target_os = "macos")]
    {
        use winit::platform::macos::EventLoopBuilderExtMacOS;
        builder.with_default_menu(false);
    }
    let event_loop = builder.build().expect("an event loop");
    let mut app = app::App::new(event_loop.create_proxy(), connection, host, dry);
    if let Err(e) = event_loop.run_app(&mut app) {
        eprintln!("glidecast: {e}");
        exit(1);
    }
}

fn usage() -> ! {
    eprintln!("{USAGE}");
    exit(2);
}
