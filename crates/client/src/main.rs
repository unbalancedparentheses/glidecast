//! glidecast's client: the niri desktop in a window, fitted and zoomable, with a bar of its
//! workspaces and windows to jump to, as video from glidecast-server.
//!
//!   glidecast                 the server connected to last (`last_server`); the first time,
//!                             the glidecast servers found (the tailnet, and those
//!                             remembered), to pick one. Glidecast.app (macOS) is this
//!   glidecast --video HOST[:PORT] [--fingerprint HEX] [--host desktop]
//!   glidecast --notify-test   one notification, as the desktop's show (macOS)
//!   glidecast --pair HOST     pair with the PIN `glidecast-server pair` shows there
//!   glidecast --wake HOST     Wake-on-LAN (also tried when a remembered server doesn't
//!                             answer); GLIDECAST_WAKE_CMD='ssh pi wakeonlan {mac}' from afar
//!   glidecast --fingerprint-self
//!   glidecast --version      the version and the commit it was built from (also in the title)
//!   glidecast [--video HOST] --window "TITLE, APP ID OR NIRI ID" [--window …] [--desktop]
//!                             single windows, each in a Mac window of its own (niri casts
//!                             them wherever they are); the whole desktop too with --desktop.
//!                             In the desktop's window, a right click on a window in the bar
//!                             does the same
//!     --video        a glidecast server (UDP port 7420 unless given)
//!     --fingerprint  the server's certificate fingerprint; without it, the one remembered in
//!                    known_servers, or else the first one seen (trust on first use)
//!     --host         ssh name of the desktop, for niri's window list and actions
//!     --bench N      type x / BackSpace N times and time each to the screen; only against a
//!                    desktop where typing is harmless
//!     --decode-bench FILE  decode frames saved by a run with GLIDECAST_RECORD=FILE, with each
//!                    of this platform's decoders, at typing pace (GLIDECAST_GAP_MS, 700)
//!   GLIDECAST_DRY=1: watch only; no input reaches the desktop and no niri actions run.
//!   GLIDECAST_TEST_SECS=N (with --window): the windows drawn in the background, never shown
//!   or focused, for N seconds; then what each drew is printed (scripts/test-window-live.sh).

mod app;
mod bar;
mod decode;
mod hosts;
mod keys;
#[cfg(target_os = "macos")]
mod macos;
mod niri;
mod notify;
mod predict;
mod render;
mod stats;
mod strip;
mod tiles;
mod video;
mod views;
#[cfg(target_os = "macos")]
mod vt;

use std::process::exit;
use std::sync::Arc;

use winit::event_loop::EventLoop;

use crate::app::{Bench, Remote, UserEvent};

const USAGE: &str = "usage: glidecast [--video HOST[:PORT] [--fingerprint HEX]] \
[--host SSH-NAME] [--bench N] [--window SPEC]… [--desktop]\n       glidecast --pair HOST\n       glidecast --wake HOST\n       glidecast --fingerprint-self\n       glidecast --notify-test\n       glidecast --version\n       \
glidecast --decode-bench FILE";

fn main() {
    let mut host = String::from("desktop");
    let mut server: Option<String> = None;
    let mut fingerprint = None;
    let mut bench = None;
    let mut windows: Vec<String> = vec![];
    let mut desktop = false;
    // An app started by the Finder on older macOS gets a -psn_ argument: not ours.
    let mut args = std::env::args().skip(1).filter(|a| !a.starts_with("-psn_"));
    while let Some(a) = args.next() {
        if a == "--version" || a == "-V" {
            println!("glidecast {}", env!("GLIDECAST_VERSION"));
            return;
        }
        if a == "--desktop" {
            desktop = true;
            continue;
        }
        if a == "--notify-test" {
            notify::test();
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
            ("--pair", Some(v)) => match hosts::pair(&v) {
                Ok(()) => return,
                Err(e) => fail(e),
            },
            ("--wake", Some(v)) => match hosts::wake(&v) {
                Ok(()) => return,
                Err(e) => fail(e),
            },
            ("--host", Some(v)) => host = v,
            ("--video", Some(v)) => server = Some(v),
            ("--fingerprint", Some(v)) => fingerprint = Some(v),
            ("--window", Some(v)) => windows.push(v),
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
    // Nothing said: the server of last time, or else the servers found, to pick from.
    let mut from_last = false;
    if server.is_none() {
        server = hosts::last();
        from_last = server.is_some();
    }
    if server.is_none() {
        server = Some(hosts::pick().unwrap_or_else(|| exit(1)));
    }
    let another = |e: String| {
        if from_last {
            format!("{e}\n(the server connected to last; `glidecast --video HOST` for another)")
        } else {
            e
        }
    };

    let mut builder = EventLoop::<UserEvent>::with_user_event();
    #[cfg(target_os = "macos")]
    {
        use winit::platform::macos::EventLoopBuilderExtMacOS;
        builder.with_default_menu(false);
        // A benchmark runs beside whatever the user is doing: no Dock icon, no menu bar, and
        // never made the active app (its window would take the keyboard).
        if bench.is_some() || std::env::var_os("GLIDECAST_TEST_SECS").is_some() {
            use winit::platform::macos::ActivationPolicy;
            builder
                .with_activation_policy(ActivationPolicy::Accessory)
                .with_activate_ignoring_other_apps(false);
        }
    }
    let event_loop = builder.build().expect("an event loop");
    let proxy = event_loop.create_proxy();
    // The desktop's notifications: a click brings the viewer (and the window it came from).
    if bench.is_none() {
        let p = std::sync::Mutex::new(proxy.clone());
        notify::init(move |w| drop(p.lock().unwrap().send_event(UserEvent::Notified(w))));
    }

    // niri through the video server, when it offers that.
    let mut niri_via = None;
    let (remote, stats, desk) = match server {
        Some(addr) => {
            let addr = hosts::with_port(&addr);
            // Set once a connection is made: a failed attempt's end isn't the window's.
            let live = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let connect = || {
                let (wake, closed) = (proxy.clone(), proxy.clone());
                let live = live.clone();
                let niri_events = std::sync::Mutex::new(proxy.clone());
                video::connect(
                    &addr,
                    fingerprint.clone(),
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
                    {
                        let win = std::sync::Mutex::new(proxy.clone());
                        move |n| drop(win.lock().unwrap().send_event(UserEvent::Window(n)))
                    },
                    move |why| {
                        if live.load(std::sync::atomic::Ordering::Relaxed) {
                            drop(closed.send_event(UserEvent::Closed(why)));
                        }
                    },
                )
            };
            // A remembered server that doesn't answer may be asleep: wake it (Wake-on-LAN,
            // if it told us its address) and keep trying for two minutes.
            let c = match connect() {
                Ok(c) => c,
                Err(e) if hosts::mac_for(&addr).is_some() && !e.contains("not authorized") => {
                    eprintln!("glidecast: {e}; waking {addr}");
                    if let Err(w) = hosts::wake(&addr) {
                        fail(format!("{e}; {w}"));
                    }
                    let until = std::time::Instant::now() + std::time::Duration::from_secs(120);
                    loop {
                        std::thread::sleep(std::time::Duration::from_secs(5));
                        match connect() {
                            Ok(c) => break c,
                            Err(e) if std::time::Instant::now() > until => fail(another(e)),
                            Err(_) => {}
                        }
                    }
                }
                Err(e) => fail(another(e)),
            };
            live.store(true, std::sync::atomic::Ordering::Relaxed);
            // (Not a test run's server: GLIDECAST_TEST_SECS.)
            if std::env::var_os("GLIDECAST_TEST_SECS").is_none() {
                hosts::remember_last(&addr);
            }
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
                predict: c.predict,
                wins: c.wins,
            };
            (remote, c.stats, (c.width, c.height))
        }
        None => unreachable!("a server was picked above"),
    };

    let mut app = app::App::new(proxy, remote, stats, desk, host, dry, bench.map(Bench::new));
    if !windows.is_empty() {
        app.single_windows(windows, desktop);
    }
    if let Some(sender) = niri_via {
        app.niri_through(move |json| sender.niri(json));
    }
    if let Err(e) = event_loop.run_app(&mut app) {
        fail(e);
    }
}

fn fail(e: impl std::fmt::Display) -> ! {
    eprintln!("glidecast: {e}");
    // Started as an app (no terminal to read this in): an alert says it.
    #[cfg(target_os = "macos")]
    {
        use std::io::IsTerminal;
        if !std::io::stderr().is_terminal() {
            let _ = std::process::Command::new("/usr/bin/osascript")
                .args([
                    "-e",
                    "on run argv",
                    "-e",
                    "display alert \"glidecast\" message (item 1 of argv) as critical",
                    "-e",
                    "end run",
                    &e.to_string(),
                ])
                .output();
        }
    }
    exit(1);
}

fn usage() -> ! {
    eprintln!("{USAGE}");
    exit(2);
}
