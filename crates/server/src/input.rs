//! Input: the client's pointer and keys into the compositor, through the wlroots virtual
//! pointer and the virtual keyboard protocols (what wayvnc uses on niri too).
//!
//! Keys arrive as X keysyms (what the client's user typed). The virtual keyboard has its own
//! keymap, ours (`Keymap`); each keysym is pressed as the key that makes it there, with Shift
//! added for the moment if it is on the shifted level and Shift isn't down. So the client's
//! and the desktop's layouts don't need to match. Modifier state is ours to report too: an
//! xkb state follows every key and its modifiers go out after each.

use std::collections::HashMap;
use std::io::Write as _;
use std::os::fd::AsFd;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use glidecast_proto::wire::Msg;
use wayland_client::protocol::{wl_output, wl_pointer, wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, delegate_noop};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1,
    zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1,
};
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1,
    zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1,
};
use xkbcommon::xkb;

use crate::place::{self, P, Places};

/// The virtual keyboard's keymap, and where each keysym is on it.
#[derive(Clone)]
pub struct Keymap {
    pub keymap: xkb::Keymap,
    /// keysym → (evdev keycode, needs Shift)
    keys: HashMap<u32, (u32, bool)>,
}

impl Keymap {
    /// An xkb keymap from RMLVO names (empty strings take the defaults: us).
    pub fn new(layout: &str, variant: &str) -> Result<Keymap, String> {
        let ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let keymap = xkb::Keymap::new_from_names(
            &ctx,
            "",
            "",
            layout,
            variant,
            None,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )
        .ok_or_else(|| format!("no xkb keymap for layout {layout:?} {variant:?}"))?;
        Ok(Keymap {
            keys: index(&keymap),
            keymap,
        })
    }

    /// This keymap with `keysym` on a key of its own, one the keymap has no symbols for:
    /// characters the layout lacks (ñ, á, € on us) can still be typed, as wtype does. None if
    /// no key is free.
    pub fn with_extra(&self, keysym: u32) -> Option<Keymap> {
        let k = &self.keymap;
        let (min, max) = (k.min_keycode().raw(), k.max_keycode().raw());
        let name = (min..=max).rev().find_map(|code| {
            let key = xkb::Keycode::new(code);
            (k.num_layouts_for_key(key) == 0 && code > 8)
                .then(|| k.key_get_name(key).map(str::to_string))
                .flatten()
        })?;
        let sym = xkb::keysym_get_name(xkb::Keysym::new(keysym));
        if sym.is_empty() || sym == "NoSymbol" {
            return None;
        }
        let mut text = self.text();
        let start = text.find("xkb_symbols")?;
        let end = start + text[start..].find("\n};")?;
        text.insert_str(end, &format!("\n\tkey <{name}> {{ [ {sym} ] }};"));
        let ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let keymap = xkb::Keymap::new_from_string(
            &ctx,
            text,
            xkb::KEYMAP_FORMAT_TEXT_V1,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )?;
        Some(Keymap {
            keys: index(&keymap),
            keymap,
        })
    }

    /// The evdev code making `keysym`, and whether it needs Shift.
    pub fn find(&self, keysym: u32) -> Option<(u32, bool)> {
        self.keys.get(&keysym).copied()
    }

    pub fn text(&self) -> String {
        self.keymap.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1)
    }
}

/// keysym → (evdev keycode, needs Shift), for every keysym the keymap has at its first two
/// levels.
fn index(keymap: &xkb::Keymap) -> HashMap<u32, (u32, bool)> {
    let shift = 1 << keymap.mod_get_index(xkb::MOD_NAME_SHIFT);
    let mut keys = HashMap::new();
    let (min, max) = (keymap.min_keycode().raw(), keymap.max_keycode().raw());
    // Lowest keycode and level first: the plain key wins over a keypad one.
    for level in 0..2 {
        for code in min..=max {
            let key = xkb::Keycode::new(code);
            if level >= keymap.num_levels_for_key(key, 0) {
                continue;
            }
            let mut masks = [0u32; 4];
            let n = keymap.key_get_mods_for_level(key, 0, level, &mut masks);
            // Only levels reached with nothing or Shift alone.
            let Some(&mask) = masks[..n].iter().find(|&&m| m == 0 || m == shift) else {
                continue;
            };
            for sym in keymap.key_get_syms_by_level(key, 0, level) {
                keys.entry(sym.raw())
                    .or_insert((code.saturating_sub(8), mask == shift));
            }
        }
    }
    keys
}

/// The keymap goes over as a file.
fn upload(keyboard: &ZwpVirtualKeyboardV1, keymap: &Keymap) -> Result<(), String> {
    let text = keymap.text();
    let fd = rustix::fs::memfd_create("glidecast-keymap", rustix::fs::MemfdFlags::CLOEXEC)
        .map_err(|e| e.to_string())?;
    let mut f = std::fs::File::from(fd);
    f.write_all(text.as_bytes())
        .and_then(|()| f.write_all(&[0]))
        .map_err(|e| e.to_string())?;
    keyboard.keymap(1, f.as_fd(), text.len() as u32 + 1); // 1: XKB_V1
    Ok(())
}

struct Globals {
    seat: Option<wl_seat::WlSeat>,
    output: Vec<(wl_output::WlOutput, String)>,
    pointer: Option<ZwlrVirtualPointerManagerV1>,
    keyboard: Option<ZwpVirtualKeyboardManagerV1>,
}

/// A virtual pointer and keyboard on the compositor.
pub struct Injector {
    conn: Connection,
    /// Our queue, read now and then: a client that never reads what the compositor sends it
    /// (output and seat changes) fills its socket until the compositor gives up on it.
    queue: EventQueue<Globals>,
    globals: Globals,
    pointer: ZwlrVirtualPointerV1,
    keyboard: ZwpVirtualKeyboardV1,
    keymap: Keymap,
    state: xkb::State,
    shift: xkb::ModMask,
    /// The desktop's size: absolute motion is relative to it.
    size: (u32, u32),
    /// keysym → evdev code it was pressed as (and whether on the uinput keyboard), so its
    /// release lifts the same key.
    down: HashMap<u32, (u32, bool)>,
    /// A real keyboard (uinput) for the keys the desktop's layout has, so niri's key
    /// bindings work; and that layout (the virtual keyboard's keymap grows past it).
    uinput: Option<(crate::uinput::Uinput, Keymap)>,
    buttons: Vec<u32>,
    start: Instant,
    /// GLIDECAST_VERBOSE: every button, wheel and modifier injected is logged.
    verbose: bool,
    /// Where the pointer was put last (desktop pixels): for the log, and where it goes back
    /// to after a strip drag.
    at: (u32, u32),
    /// A strip drag going on (feature::STRIP): its gesture, the total moved, and whether we
    /// pressed Super for it (else the client holds it).
    drag: Option<(u8, f32, bool)>,
    /// The last drag let go: its repeats start nothing.
    dragged: Option<u8>,
    /// When each drag movement went to the compositor, for the video thread to tag frames.
    pub strip: Option<Arc<Mutex<glidecast_proto::strip::Log>>>,
    /// The pointer onto single windows (feature::WINDOW_POINTER).
    pub windows: Option<WindowInput>,
}

/// The pointer onto single windows wherever niri shows them (feature::WINDOW_POINTER;
/// place.rs): the client says which point of which window's picture, the server finds where
/// that is on the output.
pub struct WindowInput {
    places: Arc<Places>,
    /// niri's socket: where windows are (guesses), and focusing one.
    niri: std::path::PathBuf,
    /// The window point the pointer was sent to last (stream, picture pixel); None once a
    /// `PointerMotion` (desktop coordinates) came.
    target: Option<(u16, P)>,
    /// Presses not made (the window couldn't be found): their releases aren't either.
    dropped: Vec<u32>,
    /// Windows a hover couldn't find, and niri's events count then: not looked for again
    /// on hovers until niri says something moved.
    lost: HashMap<u16, u64>,
    /// The output's transform: the virtual pointer's points are in the panel's orientation,
    /// places on the screen (and in the casts) aren't (a nested niri's is upside down).
    transform: place::Transform,
}

impl WindowInput {
    /// For output `output` (niri's name for it).
    pub fn new(places: Arc<Places>, niri: std::path::PathBuf, output: &str) -> WindowInput {
        let transform = crate::wm::ask_blocking(&niri, r#""Outputs""#)
            .and_then(|o| {
                o["Ok"]["Outputs"][output]["logical"]["transform"]
                    .as_str()
                    .map(place::Transform::parse)
            })
            .unwrap_or_default();
        WindowInput {
            places,
            niri,
            target: None,
            dropped: vec![],
            lost: HashMap::new(),
            transform,
        }
    }
}

/// How long a look for a window may take: a click (which may bring the window on screen,
/// niri sliding it there) and a hover.
const PLACE_CLICK: Duration = Duration::from_millis(1500);
const PLACE_HOVER: Duration = Duration::from_millis(400);
/// How long to wait for the window's cast to say where the pointer is after a move: a few of
/// niri's frames (none comes if the pointer went from off the window to off it).
const LOOK: Duration = Duration::from_millis(60);

/// The real desktop, for [`place::place`].
struct Live<'a> {
    inj: &'a mut Injector,
    places: Arc<Places>,
    niri: std::path::PathBuf,
    stream: u16,
    window: u64,
    seq: u64,
    until: Instant,
    puts: u32,
}

impl place::Desk for Live<'_> {
    fn size(&self) -> (i32, i32) {
        (self.inj.size.0 as i32, self.inj.size.1 as i32)
    }

    fn put(&mut self, p: P) {
        self.inj.put_on_screen(p);
        self.puts += 1;
        // Once niri has the move, buffers it renders show it.
        let _ = self.inj.queue.roundtrip(&mut self.inj.globals);
        self.seq = self.places.seq(self.stream);
    }

    fn look(&mut self) -> Option<Option<P>> {
        self.places
            .wait(self.stream, self.seq, LOOK)
            .or_else(|| self.places.current(self.stream))
    }

    fn focus(&mut self) {
        let json = format!(r#"{{"Action":{{"FocusWindow":{{"id":{}}}}}}}"#, self.window);
        let _ = crate::wm::ask_blocking(&self.niri, &json);
        // niri starts sliding it on at its next frame.
        std::thread::sleep(Duration::from_millis(20));
    }

    fn guesses(&mut self) -> (Vec<P>, bool) {
        let windows = crate::wm::ask_blocking(&self.niri, r#""Windows""#);
        let workspaces = crate::wm::ask_blocking(&self.niri, r#""Workspaces""#);
        match (windows, workspaces) {
            (Some(w), Some(ws)) => place::guesses(&w, &ws, self.window, self.size()),
            _ => (vec![], true),
        }
    }

    fn expired(&self) -> bool {
        Instant::now() >= self.until
    }
}

/// Super (niri's Mod), left and right.
const SUPER_L: u32 = 0xffeb;
const SUPER_R: u32 = 0xffec;

impl Injector {
    /// `real`: the output is a physical one, so its compositor reads the real input devices
    /// and a uinput keyboard reaches it (else, a headless or nested compositor: never).
    pub fn new(
        output: &str,
        size: (u32, u32),
        keymap: Keymap,
        real: bool,
    ) -> Result<Injector, String> {
        let conn = Connection::connect_to_env().map_err(|e| format!("wayland: {e}"))?;
        let mut queue = conn.new_event_queue();
        let qh = queue.handle();
        conn.display().get_registry(&qh, ());
        let mut g = Globals {
            seat: None,
            output: vec![],
            pointer: None,
            keyboard: None,
        };
        queue.roundtrip(&mut g).map_err(|e| e.to_string())?;
        queue.roundtrip(&mut g).map_err(|e| e.to_string())?;
        let seat = g.seat.clone().ok_or("no seat")?;
        let pm = g
            .pointer
            .clone()
            .ok_or("the compositor has no virtual pointer")?;
        let km = g
            .keyboard
            .clone()
            .ok_or("the compositor has no virtual keyboard")?;
        let out = g.output.iter().find(|o| o.1 == output).map(|o| &o.0);
        let pointer = if pm.version() >= 2 {
            pm.create_virtual_pointer_with_output(Some(&seat), out, &qh, ())
        } else {
            pm.create_virtual_pointer(Some(&seat), &qh, ())
        };
        let keyboard = km.create_virtual_keyboard(&seat, &qh, ());

        upload(&keyboard, &keymap)?;
        let uinput = if !real {
            eprintln!(
                "glidecast-server: input: keys through the Wayland virtual keyboard ({output} isn't a physical output)"
            );
            None
        } else if std::env::var_os("GLIDECAST_UINPUT").is_some_and(|v| v == "0") {
            eprintln!(
                "glidecast-server: input: keys through the Wayland virtual keyboard (GLIDECAST_UINPUT=0)"
            );
            None
        } else {
            match crate::uinput::Uinput::new("glidecast keyboard") {
                Ok(u) => {
                    eprintln!(
                        "glidecast-server: input: keys through a uinput keyboard (the compositor's key bindings work); characters the layout lacks through the virtual keyboard"
                    );
                    Some((u, keymap.clone()))
                }
                Err(e) => {
                    eprintln!(
                        "glidecast-server: input: keys through the Wayland virtual keyboard ({e}; niri's key bindings won't fire: the uinput group, or /dev/uinput)"
                    );
                    None
                }
            }
        };
        let state = xkb::State::new(&keymap.keymap);
        let shift = 1 << keymap.keymap.mod_get_index(xkb::MOD_NAME_SHIFT);
        // Wait until the compositor has made the devices and taken the keymap: keys sent
        // the moment a session starts (a reconnecting client's first burst) were lost
        // otherwise, now and then a whole burst (scripts/test-input.sh, test 4).
        queue.roundtrip(&mut g).map_err(|e| e.to_string())?;
        Ok(Injector {
            conn,
            queue,
            globals: g,
            pointer,
            keyboard,
            keymap,
            state,
            shift,
            size,
            down: HashMap::new(),
            uinput,
            buttons: vec![],
            start: Instant::now(),
            verbose: std::env::var_os("GLIDECAST_VERBOSE").is_some(),
            at: (0, 0),
            drag: None,
            dragged: None,
            strip: None,
            windows: None,
        })
    }

    fn time(&self) -> u32 {
        self.start.elapsed().as_millis() as u32
    }

    fn modifiers(&self, extra: xkb::ModMask) {
        self.keyboard.modifiers(
            self.state.serialize_mods(xkb::STATE_MODS_DEPRESSED) | extra,
            self.state.serialize_mods(xkb::STATE_MODS_LATCHED),
            self.state.serialize_mods(xkb::STATE_MODS_LOCKED),
            self.state.serialize_layout(xkb::STATE_LAYOUT_EFFECTIVE),
        );
    }

    fn key(&mut self, keysym: u32, evdev: u32, down: bool) {
        let t = self.time();
        // On the real keyboard if the desktop's layout has it (Shift added for a shifted
        // character unless held).
        if down
            && let Some((u, base)) = &self.uinput
            && let Some((code, needs_shift)) = base.find(keysym)
            && crate::uinput::Uinput::has(code)
        {
            let shift_held = self
                .down
                .values()
                .any(|&(c, real)| real && matches!(c, 42 | 54));
            let add_shift = needs_shift && !shift_held;
            if add_shift {
                u.key(crate::uinput::KEY_LEFTSHIFT, true);
            }
            u.key(code, true);
            if add_shift {
                u.key(crate::uinput::KEY_LEFTSHIFT, false);
            }
            self.down.insert(keysym, (code, true));
            return;
        }
        if !down && let Some(&(code, true)) = self.down.get(&keysym) {
            self.down.remove(&keysym);
            if let Some((u, _)) = &self.uinput {
                u.key(code, false);
            }
            return;
        }
        if down {
            let (code, needs_shift) = match self.keymap.find(keysym) {
                Some(k) => k,
                None if evdev != 0 => (evdev, false),
                None => match self.extend(keysym) {
                    Some(k) => k,
                    None => return eprintln!("glidecast-server: no key for keysym {keysym:#x}"),
                },
            };
            let shift_down = self.state.serialize_mods(xkb::STATE_MODS_DEPRESSED) & self.shift != 0;
            let add_shift = needs_shift && !shift_down;
            if add_shift {
                self.modifiers(self.shift);
            }
            self.keyboard.key(t, code, 1);
            self.state
                .update_key(xkb::Keycode::new(code + 8), xkb::KeyDirection::Down);
            self.modifiers(0);
            self.down.insert(keysym, (code, false));
        } else if let Some((code, _)) = self.down.remove(&keysym) {
            self.keyboard.key(t, code, 0);
            self.state
                .update_key(xkb::Keycode::new(code + 8), xkb::KeyDirection::Up);
            self.modifiers(0);
        }
    }

    /// A keysym the keymap lacks: a new keymap with it on a free key, sent to the
    /// compositor, the keys held pressed again in the new state. Its key, if it worked.
    fn extend(&mut self, keysym: u32) -> Option<(u32, bool)> {
        let km = self.keymap.with_extra(keysym)?;
        if let Err(e) = upload(&self.keyboard, &km) {
            eprintln!("glidecast-server: keymap: {e}");
            return None;
        }
        let mut state = xkb::State::new(&km.keymap);
        for &(code, _) in self.down.values().filter(|d| !d.1) {
            state.update_key(xkb::Keycode::new(code + 8), xkb::KeyDirection::Down);
        }
        self.state = state;
        self.keymap = km;
        self.modifiers(0);
        self.keymap.find(keysym)
    }

    pub fn handle(&mut self, m: &Msg) {
        if self.verbose && !matches!(m, Msg::PointerMotion { .. } | Msg::WindowPointer { .. }) {
            let mods = self.state.serialize_mods(xkb::STATE_MODS_EFFECTIVE);
            eprintln!(
                "glidecast-server: input: {m:?} (pointer at {:?}, keys down {:?}, buttons {:?}, mods {mods:#x})",
                self.at,
                self.down
                    .keys()
                    .map(|k| format!("{k:#x}"))
                    .collect::<Vec<_>>(),
                self.buttons
            );
        }
        match *m {
            Msg::PointerMotion { x, y } => {
                let (w, h) = self.size;
                let x = x.clamp(0.0, w.saturating_sub(1) as f32) as u32;
                let y = y.clamp(0.0, h.saturating_sub(1) as f32) as u32;
                if let Some(wi) = &mut self.windows {
                    wi.target = None;
                }
                self.put(x, y);
            }
            Msg::WindowPointer { stream, x, y } => self.window_pointer(stream, x, y),
            Msg::Button { code, down } => {
                if !self.window_button(code, down) {
                    return;
                }
                let t = self.time(); // after looking for the window, maybe
                if down {
                    self.buttons.push(code);
                } else {
                    self.buttons.retain(|&b| b != code);
                }
                let s = if down {
                    wl_pointer::ButtonState::Pressed
                } else {
                    wl_pointer::ButtonState::Released
                };
                self.pointer.button(t, code, s);
                self.pointer.frame();
            }
            Msg::Scroll {
                axis,
                value,
                discrete,
            } => {
                if !self.window_ready() {
                    return;
                }
                let t = self.time();
                let a = if axis == 0 {
                    wl_pointer::Axis::VerticalScroll
                } else {
                    wl_pointer::Axis::HorizontalScroll
                };
                if discrete != 0 {
                    self.pointer.axis_source(wl_pointer::AxisSource::Wheel);
                    self.pointer.axis_discrete(t, a, value.into(), discrete);
                } else {
                    self.pointer.axis_source(wl_pointer::AxisSource::Finger);
                    self.pointer.axis(t, a, value.into());
                }
                self.pointer.frame();
            }
            Msg::Key {
                keysym,
                evdev,
                down,
            } => self.key(keysym, evdev, down),
            Msg::StripDrag {
                gesture,
                end,
                total,
            } => self.strip_drag(gesture, end, total),
            _ => {}
        }
    }

    /// Put the pointer at (x, y), desktop pixels.
    fn put(&mut self, x: u32, y: u32) {
        let (w, h) = self.size;
        self.at = (x, y);
        self.pointer.motion_absolute(self.time(), x, y, w, h);
        self.pointer.frame();
        if let Some(wi) = &self.windows {
            let on = wi
                .transform
                .screen((x as i32, y as i32), (w as i32, h as i32));
            wi.places.moved(on, crate::clock::now_us());
        }
    }

    /// Put the pointer at `p` on the screen (where niri shows it: the output's transform
    /// undone), if that is on the output.
    fn put_on_screen(&mut self, p: P) {
        let (w, h) = (self.size.0 as i32, self.size.1 as i32);
        if p.0 < 0 || p.1 < 0 || p.0 >= w || p.1 >= h {
            return;
        }
        let t = self
            .windows
            .as_ref()
            .map(|wi| wi.transform)
            .unwrap_or_default();
        let q = t.inject(p, (w, h));
        self.put(q.0.clamp(0, w) as u32, q.1.clamp(0, h) as u32);
    }

    /// The pointer over point (x, y) of window stream `stream`'s picture: where the window is
    /// on screen, if that is sure (or a drag goes on: where it was); else looked for, unless
    /// a hover already failed to find it since niri last moved something.
    fn window_pointer(&mut self, stream: u16, x: f32, y: f32) {
        let Some(wi) = &mut self.windows else { return };
        let p = (x.round() as i32, y.round() as i32);
        wi.target = Some((stream, p));
        let known = wi.places.offset(stream);
        let dragging = !self.buttons.is_empty();
        match known {
            Some((o, sure)) if sure || dragging => self.put_on_screen((o.0 + p.0, o.1 + p.1)),
            _ if dragging => {}
            _ => {
                let events = wi.places.events();
                if wi.lost.get(&stream) == Some(&events) {
                    return;
                }
                if self.place_window(stream, p, false).is_none()
                    && let Some(wi) = &mut self.windows
                {
                    wi.lost.insert(stream, events);
                }
            }
        }
    }

    /// Before a press or a scroll over a window's picture, the pointer really on that point
    /// of the window, which is looked for (and brought on screen) if it must be (not while
    /// a button is held: a drag goes on where it is). False: it couldn't be; leave it out.
    fn window_ready(&mut self) -> bool {
        let Some(wi) = &self.windows else { return true };
        let Some((stream, p)) = wi.target else {
            return true;
        };
        if !self.buttons.is_empty() || wi.places.on(stream, p) {
            return true;
        }
        self.place_window(stream, p, true).is_some()
    }

    /// A button, over a window's picture: pressed only where the window is (else neither it
    /// nor its release goes). False: leave it out.
    fn window_button(&mut self, code: u32, down: bool) -> bool {
        let Some(wi) = &mut self.windows else {
            return true;
        };
        if !down {
            if let Some(i) = wi.dropped.iter().position(|&c| c == code) {
                wi.dropped.remove(i);
                return false;
            }
            return true;
        }
        if self.window_ready() {
            return true;
        }
        if let Some(wi) = &mut self.windows {
            wi.dropped.push(code);
        }
        false
    }

    /// Put the pointer on point `p` of window stream `stream`'s picture (place.rs); `click`:
    /// it may bring the window on screen, and may take longer. The window's place.
    fn place_window(&mut self, stream: u16, p: P, click: bool) -> Option<P> {
        let wi = self.windows.as_ref()?;
        let (places, niri) = (wi.places.clone(), wi.niri.clone());
        let window = places.window(stream)?;
        let from = places.offset(stream).map(|(o, _)| o);
        let start = Instant::now();
        let mut live = Live {
            inj: self,
            places: places.clone(),
            niri,
            stream,
            window,
            seq: 0,
            until: start + if click { PLACE_CLICK } else { PLACE_HOVER },
            puts: 0,
        };
        let found = place::place(&mut live, p, from, click);
        let puts = live.puts;
        // Looking may have passed over other windows (niri focuses what the pointer is
        // over): the focus back on this one, as its Mac window has it.
        if puts > 1 && found.is_some() {
            place::Desk::focus(&mut live);
        }
        match found {
            Some(o) => {
                places.found(stream, o);
                if self.verbose || puts > 2 {
                    eprintln!(
                        "glidecast-server: input: window {window} (stream {stream}) found at {o:?} in {puts} moves, {} ms",
                        start.elapsed().as_millis()
                    );
                }
            }
            None if click || self.verbose => eprintln!(
                "glidecast-server: input: window {window} (stream {stream}) not found on screen ({} moves, {} ms){}",
                puts,
                start.elapsed().as_millis(),
                if click { "; the click is left out" } else { "" }
            ),
            None => {}
        }
        found
    }

    /// niri's view dragged as its Mod + middle-button drag does (the pointer moved by as
    /// much, relatively: niri wraps it around the output while dragging, so a drag goes
    /// on past its edges). Let go, niri settles on a column, and the pointer goes back.
    fn strip_drag(&mut self, gesture: u8, end: bool, total: f32) {
        if self.drag.is_some_and(|d| d.0 != gesture) {
            self.strip_end();
        }
        if self.drag.is_none() {
            if self.dragged == Some(gesture) {
                return;
            }
            let held = self.down.contains_key(&SUPER_L) || self.down.contains_key(&SUPER_R);
            if !held {
                self.key(SUPER_L, 0, true);
            }
            // From the middle of the output: niri tells a sideways drag from a vertical one
            // (a workspace switch) by where the pointer went, and at an edge it can't go.
            let (w, h) = self.size;
            let t = self.time();
            self.pointer.motion_absolute(t, w / 2, h / 2, w, h);
            self.pointer.frame();
            if let Some(wi) = &self.windows {
                wi.places
                    .moved(((w / 2) as i32, (h / 2) as i32), crate::clock::now_us());
            }
            self.pointer
                .button(t, BTN_MIDDLE, wl_pointer::ButtonState::Pressed);
            self.pointer.frame();
            self.buttons.push(BTN_MIDDLE);
            self.drag = Some((gesture, 0.0, !held));
            if let Some(l) = &self.strip {
                l.lock().unwrap().begin(crate::clock::now_us(), gesture);
            }
        }
        let d = self.drag.as_mut().unwrap();
        let delta = total - d.1;
        if delta != 0.0 && delta.is_finite() {
            d.1 = total;
            self.pointer.motion(self.time(), delta.into(), 0.0);
            self.pointer.frame();
            if let Some(l) = &self.strip {
                l.lock().unwrap().moved(crate::clock::now_us(), total);
            }
        }
        if end {
            self.strip_end();
        }
    }

    /// Let go of the strip drag: the button, Super if we pressed it, the pointer back.
    fn strip_end(&mut self) {
        let Some((gesture, _, pressed)) = self.drag.take() else {
            return;
        };
        let t = self.time();
        self.pointer
            .button(t, BTN_MIDDLE, wl_pointer::ButtonState::Released);
        self.pointer.frame();
        self.buttons.retain(|&b| b != BTN_MIDDLE);
        if pressed {
            self.key(SUPER_L, 0, false);
        }
        self.put(self.at.0, self.at.1);
        self.dragged = Some(gesture);
        if let Some(l) = &self.strip {
            l.lock().unwrap().end(crate::clock::now_us());
        }
    }

    /// Keys or buttons down.
    fn holding(&self) -> bool {
        !self.down.is_empty() || !self.buttons.is_empty()
    }

    /// Let go of everything still held (the client went away mid-press).
    pub fn release_all(&mut self) {
        self.strip_end();
        for sym in self.down.keys().copied().collect::<Vec<_>>() {
            self.key(sym, 0, false);
        }
        for b in std::mem::take(&mut self.buttons) {
            self.pointer
                .button(self.time(), b, wl_pointer::ButtonState::Released);
            self.pointer.frame();
        }
        let _ = crate::wl::flush(&self.conn, Duration::from_secs(2));
    }

    /// Inject everything from `rx` until it closes. `heard_us`: when the client was last
    /// heard from (`clock::now_us`); with keys held and the client silent for [`STUCK`],
    /// they are let go ([`stuck`]).
    pub fn run(mut self, rx: Receiver<Msg>, heard_us: Arc<AtomicU64>) {
        loop {
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(m) => {
                    self.handle(&m);
                    while let Ok(m) = rx.try_recv() {
                        self.handle(&m);
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            let silent = crate::clock::now_us().saturating_sub(heard_us.load(Ordering::Relaxed));
            if self.holding() && stuck(Duration::from_micros(silent)) {
                eprintln!(
                    "glidecast-server: input: keys held and nothing from the client for {} ms: letting go",
                    silent / 1000
                );
                self.release_all();
            }
            // A busy compositor is waited for; what it hasn't read yet stays buffered and
            // goes with the next flush. Only a broken connection ends input.
            match crate::wl::try_flush(&self.conn, Duration::from_secs(1)) {
                Ok(true) => {}
                Ok(false) => eprintln!("glidecast-server: input: the compositor is slow to read"),
                Err(e) => {
                    eprintln!("glidecast-server: input: {e}");
                    break;
                }
            }
            if let Err(e) = crate::wl::read(&self.conn) {
                eprintln!("glidecast-server: input: {e}");
                break;
            }
            let _ = self.queue.dispatch_pending(&mut self.globals);
        }
        self.release_all();
        self.pointer.destroy();
        self.keyboard.destroy();
        let _ = crate::wl::flush(&self.conn, Duration::from_secs(1));
    }
}

/// The middle button (evdev), held for niri's view drag.
const BTN_MIDDLE: u32 = 0x112;

/// Keys held with nothing from the client for this long: it is gone (a live client pings
/// every 500 ms, so this is two pings missed and then some), and so are its key releases.
/// Letting go stops the compositor repeating a key forever. Holding a key down for longer is
/// fine as long as the client is there.
pub const STUCK: Duration = Duration::from_millis(1200);

/// Whether keys held through `silent` (nothing heard from the client) are stuck.
pub fn stuck(silent: Duration) -> bool {
    silent >= STUCK
}

impl Dispatch<wl_registry::WlRegistry, ()> for Globals {
    fn event(
        g: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        else {
            return;
        };
        match interface.as_str() {
            "wl_seat" if g.seat.is_none() => g.seat = Some(registry.bind(name, 1, qh, ())),
            "wl_output" => {
                let o = registry.bind(name, version.min(4), qh, ());
                g.output.push((o, String::new()));
            }
            "zwlr_virtual_pointer_manager_v1" => {
                g.pointer = Some(registry.bind(name, version.min(2), qh, ()));
            }
            "zwp_virtual_keyboard_manager_v1" => {
                g.keyboard = Some(registry.bind(name, 1, qh, ()));
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_output::WlOutput, ()> for Globals {
    fn event(
        g: &mut Self,
        output: &wl_output::WlOutput,
        event: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Name { name } = event
            && let Some(o) = g.output.iter_mut().find(|o| o.0 == *output)
        {
            o.1 = name;
        }
    }
}

delegate_noop!(Globals: ignore wl_seat::WlSeat);
delegate_noop!(Globals: ignore ZwlrVirtualPointerManagerV1);
delegate_noop!(Globals: ignore ZwlrVirtualPointerV1);
delegate_noop!(Globals: ignore ZwpVirtualKeyboardManagerV1);
delegate_noop!(Globals: ignore ZwpVirtualKeyboardV1);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn held_keys_go_when_the_client_does() {
        // Pings every 500 ms: one late is not gone; two missed and then some is.
        assert!(!stuck(Duration::from_millis(600)));
        assert!(!stuck(Duration::from_millis(1100)));
        assert!(stuck(Duration::from_millis(1300)));
    }

    #[test]
    fn keysyms_to_keys() {
        let k = Keymap::new("us", "").unwrap();
        // evdev codes: KEY_A 30, KEY_1 2, KEY_ENTER 28, KEY_LEFTSHIFT 42, KEY_LEFTMETA 125.
        assert_eq!(k.find(0x61), Some((30, false))); // a
        assert_eq!(k.find(0x41), Some((30, true))); // A
        assert_eq!(k.find(0x31), Some((2, false))); // 1
        assert_eq!(k.find(0x21), Some((2, true))); // !
        assert_eq!(k.find(0xFF0D), Some((28, false))); // Return
        assert_eq!(k.find(0xFFE1), Some((42, false))); // Shift_L
        assert_eq!(k.find(0xFFEB), Some((125, false))); // Super_L
        assert_eq!(k.find(0xFF51), Some((105, false))); // Left
        assert_eq!(k.find(0x0100_20AC), None); // € is not on us
        // All of them within the uinput keyboard's keys (Insert 110 and V 47: ⌘V's paste).
        assert_eq!(k.find(0xFF63), Some((110, false)));
        for sym in [0x61, 0x76, 0xFF0D, 0xFFE1, 0xFFEB, 0xFF51, 0xFF63] {
            assert!(crate::uinput::Uinput::has(k.find(sym).unwrap().0));
        }
    }

    #[test]
    fn characters_the_layout_lacks_get_a_key() {
        let k = Keymap::new("us", "").unwrap();
        assert_eq!(k.find(0xF1), None); // ñ
        let k = k.with_extra(0xF1).unwrap();
        let (n, shift) = k.find(0xF1).unwrap();
        assert!(!shift);
        // The rest stays where it was.
        assert_eq!(k.find(0x61), Some((30, false)));
        // More: each on a key of its own.
        let k = k.with_extra(0xD1).unwrap().with_extra(0x0100_20AC).unwrap(); // Ñ, €
        let (big, _) = k.find(0xD1).unwrap();
        let (euro, _) = k.find(0x0100_20AC).unwrap();
        assert_eq!(k.find(0xF1), Some((n, false)));
        assert!(n != big && big != euro && n != euro);
        // á ü ¿ ¡ too.
        let k = [0xE1, 0xFC, 0xBF, 0xA1]
            .iter()
            .fold(k, |k, &s| k.with_extra(s).unwrap());
        assert!(
            [0xE1, 0xFC, 0xBF, 0xA1]
                .iter()
                .all(|&s| k.find(s).is_some())
        );
    }
}
