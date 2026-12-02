//! glidecast's client: the niri desktop in a window, fitted and zoomable, with a bar of its
//! workspaces and windows to jump to. The picture comes over VNC (wayvnc on the desktop's
//! localhost, through an ssh tunnel; the default) or as video from glidecast-server.
//!
//!   glidecast [--port 5901] [--host desktop]
//!   glidecast --video HOST[:PORT] [--fingerprint HEX] [--host desktop]
//!   glidecast --fingerprint-self
//!   glidecast --version      the version and the commit it was built from (also in the title)
//!     --port         the local end of the tunnel to wayvnc
//!     --video        a glidecast server (UDP port 7420 unless given)
//!     --fingerprint  the server's certificate fingerprint; without it, the one remembered in
//!                    known_servers, or else the first one seen (trust on first use)
//!     --host         ssh name of the desktop, for niri's window list and actions
//!     --bench N      type x / BackSpace N times and time each to the screen; only against a
//!                    desktop where typing is harmless
//!     --decode-bench FILE  decode frames saved by a run with GLIDECAST_RECORD=FILE, with each
//!                    of this platform's decoders, at typing pace (GLIDECAST_GAP_MS, 700)
//!   GLIDECAST_DRY=1: watch only; no input reaches the desktop and no niri actions run.

mod app;
mod bar;
mod decode;
mod keys;
#[cfg(target_os = "macos")]
mod macos;
mod niri;
mod render;
mod rfb;
mod stats;
mod tiles;
mod video;
#[cfg(target_os = "macos")]
mod vt;
mod zrle;

use std::process::exit;
use std::sync::Arc;

use glidecast_proto::wire::DEFAULT_PORT;
use winit::event_loop::EventLoop;

use crate::app::{Bench, Remote, UserEvent};
use crate::stats::Stats;

const USAGE: &str = "usage: glidecast [--port N | --video HOST[:PORT] [--fingerprint HEX]] \
[--host SSH-NAME] [--bench N]\n       glidecast --fingerprint-self\n       glidecast --version\n       \
glidecast --decode-bench FILE";

fn main() {
    let mut port: u16 = 5901;
    let mut host = String::from("desktop");
    let mut server: Option<String> = None;
    let mut fingerprint = None;
    let mut bench = None;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        if a == "--version" || a == "-V" {
            println!("glidecast {}", env!("GLIDECAST_VERSION"));
            return;
        }
        if a == "--fingerprint-self" {
            let dir = glidecast_net::config_dir();
            match glidecast_net::Identity::load_or_create(&dir, "client") {
                Ok(id) => println!("{}", id.fingerprint()),
                Err(e) => fail(e),
            }
            return;
        }
        match (a.as_str(), args.next()) {
            ("--port", Some(v)) => port = v.parse().unwrap_or_else(|_| usage()),
            ("--host", Some(v)) => host = v,
            ("--video", Some(v)) => server = Some(v),
            ("--fingerprint", Some(v)) => fingerprint = Some(v),
            ("--bench", Some(v)) => bench = Some(v.parse().unwrap_or_else(|_| usage())),
            ("--decode-bench", Some(v)) => {
                // GLIDECAST_GAP_MS between frames, 700 (typing pace) unless given.
                let gap = std::env::var("GLIDECAST_GAP_MS")
                    .ok()
                    .and_then(|g| g.parse().ok())
                    .unwrap_or(700);
                match decode::bench(&v, std::time::Duration::from_millis(gap)) {
                    Ok(()) => return,
                    Err(e) => fail(e),
                }
            }
            _ => usage(),
        }
    }
    let dry = std::env::var_os("GLIDECAST_DRY").is_some_and(|v| !v.is_empty() && v != "0");

    let mut builder = EventLoop::<UserEvent>::with_user_event();
    #[cfg(target_os = "macos")]
    {
        use winit::platform::macos::EventLoopBuilderExtMacOS;
        builder.with_default_menu(false);
        // A benchmark runs beside whatever the user is doing: no Dock icon, no menu bar, and
        // never made the active app (its window would take the keyboard).
        if bench.is_some() {
            use winit::platform::macos::ActivationPolicy;
            builder
                .with_activation_policy(ActivationPolicy::Accessory)
                .with_activate_ignoring_other_apps(false);
        }
    }
    let event_loop = builder.build().expect("an event loop");
    let proxy = event_loop.create_proxy();

    // niri through the video server, when it offers that.
    let mut niri_via = None;
    let (remote, stats, desk) = match server {
        Some(addr) => {
            let addr = if addr
                .rsplit_once(':')
                .is_some_and(|(_, p)| p.parse::<u16>().is_ok())
                && !addr.ends_with(']')
            {
                addr
            } else {
                format!("{addr}:{DEFAULT_PORT}")
            };
            let (wake, closed) = (proxy.clone(), proxy.clone());
            let niri_events = std::sync::Mutex::new(proxy.clone());
            let c = video::connect(
                &addr,
                fingerprint,
                dry,
                move || drop(wake.send_event(UserEvent::Picture)),
                move |line| {
                    if let Some(ev) = niri::Event::parse(&line) {
                        let _ = niri_events.lock().unwrap().send_event(UserEvent::Niri(ev));
                    }
                },
                {
                    let link = std::sync::Mutex::new(proxy.clone());
                    move |l| drop(link.lock().unwrap().send_event(UserEvent::Link(l)))
                },
                move |why| drop(closed.send_event(UserEvent::Closed(why))),
            )
            .unwrap_or_else(|e| fail(e));
            if c.wm {
                niri_via = Some(c.sender.clone());
            }
            let remote = Remote::Video {
                sender: c.sender,
                slot: c.slot,
                clock: c.clock,
                regions: c.regions,
                overview: c.overview,
                lossless: c.lossless,
            };
            (remote, c.stats, (c.width, c.height))
        }
        None => {
            let c = rfb::connect(port, dry).unwrap_or_else(|e| fail(e));
            let desk = (c.width, c.height);
            let remote = Remote::Vnc {
                sender: c.sender.clone(),
                pending: Default::default(),
                connection: Some(c),
            };
            (remote, Arc::new(Stats::new("vnc")), desk)
        }
    };

    let mut app = app::App::new(proxy, remote, stats, desk, host, dry, bench.map(Bench::new));
    if let Some(sender) = niri_via {
        app.niri_through(move |json| sender.niri(json));
    }
    if let Err(e) = event_loop.run_app(&mut app) {
        fail(e);
    }
}

fn fail(e: impl std::fmt::Display) -> ! {
    eprintln!("glidecast: {e}");
    exit(1);
}

fn usage() -> ! {
    eprintln!("{USAGE}");
    exit(2);
}
