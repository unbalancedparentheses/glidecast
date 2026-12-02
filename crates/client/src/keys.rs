//! Keys to X keysyms, and glidecast's own shortcuts.
//!
//! Every key goes to the desktop except Ctrl+Alt (⌃⌥ on the Mac) shortcuts. Special keys
//! and modifiers go by physical key; the rest by the character typed with Shift but without
//! Alt, Ctrl or Super: the desktop applies those itself, and a keysym like `å` (what ⌥A types
//! on a Mac) has no key on the desktop's keymap. winit reports ⌘ as Super, so on the Mac ⌘
//! is Super there too: niri's Mod, and ⌘ shortcuts are niri's.

/// Super_L: niri's Mod (⌘ on the Mac).
pub const SUPER: u32 = 0xFFEB;

use winit::keyboard::{Key, KeyCode, ModifiersState};

/// Keysyms for keys that don't type a character, and for the modifiers, left and right apart
/// so each press and release is its own.
pub fn special(code: KeyCode) -> Option<u32> {
    use KeyCode::*;
    Some(match code {
        Enter => 0xFF0D,
        NumpadEnter => 0xFF8D,
        Tab => 0xFF09,
        Space => 0x20,
        Backspace => 0xFF08,
        Escape => 0xFF1B,
        Delete => 0xFFFF,
        Insert => 0xFF63,
        Home => 0xFF50,
        End => 0xFF57,
        PageUp => 0xFF55,
        PageDown => 0xFF56,
        ArrowLeft => 0xFF51,
        ArrowUp => 0xFF52,
        ArrowRight => 0xFF53,
        ArrowDown => 0xFF54,
        F1 => 0xFFBE,
        F2 => 0xFFBF,
        F3 => 0xFFC0,
        F4 => 0xFFC1,
        F5 => 0xFFC2,
        F6 => 0xFFC3,
        F7 => 0xFFC4,
        F8 => 0xFFC5,
        F9 => 0xFFC6,
        F10 => 0xFFC7,
        F11 => 0xFFC8,
        F12 => 0xFFC9,
        ShiftLeft => 0xFFE1,
        ShiftRight => 0xFFE2,
        ControlLeft => 0xFFE3,
        ControlRight => 0xFFE4,
        AltLeft => 0xFFE9,
        AltRight => 0xFFEA,
        SuperLeft => 0xFFEB, // ⌘ on the Mac
        SuperRight => 0xFFEC,
        _ => return None,
    })
}

/// The character's keysym: Latin-1 as itself, anything else 0x01000000 + its code point.
pub fn char_keysym(c: char) -> Option<u32> {
    let v = c as u32;
    match v {
        0..0x20 | 0x7F => None,
        0x20..0x100 => Some(v),
        _ => Some(0x0100_0000 | v),
    }
}

/// The character to send: `logical` is what winit says the key typed (Shift and Alt applied,
/// Ctrl and ⌘ not), `plain` the key with no modifiers at all. With Alt held, the plain one,
/// upper-cased under Shift.
pub fn typed(logical: &Key, plain: &Key, mods: ModifiersState) -> Option<char> {
    let first = |k: &Key| match k {
        Key::Character(s) => s.chars().next(),
        _ => None,
    };
    if mods.alt_key() {
        let c = first(plain)?;
        Some(if mods.shift_key() {
            c.to_uppercase().next().unwrap_or(c)
        } else {
            c
        })
    } else {
        first(logical)
    }
}

/// The character a keysym types, if it is one (the inverse of [`char_keysym`]).
pub fn keysym_char(sym: u32) -> Option<char> {
    match sym {
        0x20..0x7F | 0xA0..0x100 => char::from_u32(sym),
        s if s & 0xFF00_0000 == 0x0100_0000 => char::from_u32(s & 0x00FF_FFFF),
        _ => None,
    }
}

/// The keysym for a key event, with composed text: what the Mac's layout typed (a dead key's
/// accent on the next key, á; a layout's own letter, ñ; right ⌥'s characters, ™) goes as
/// that character, unless Ctrl, Super or (left) Alt is held, which make it a shortcut on
/// the desktop: then the plain key, as [`keysym`]. `compose`: right ⌥ is held (the Mac's
/// Option, not the desktop's Alt).
pub fn keysym_composed(
    code: Option<KeyCode>,
    logical: &Key,
    plain: &Key,
    text: Option<&str>,
    mods: ModifiersState,
    compose: bool,
) -> Option<u32> {
    if let Some(s) = code.and_then(special) {
        return Some(s);
    }
    let shortcut = mods.control_key() || mods.super_key() || (mods.alt_key() && !compose);
    if !shortcut
        && let Some(t) = text
        && let mut cs = t.chars()
        && let (Some(c), None) = (cs.next(), cs.next())
        && !c.is_control()
    {
        return char_keysym(c);
    }
    keysym(code, logical, plain, mods)
}

/// The keysym for a key event, or None for keys the desktop has no use for (dead keys, Fn).
pub fn keysym(
    code: Option<KeyCode>,
    logical: &Key,
    plain: &Key,
    mods: ModifiersState,
) -> Option<u32> {
    code.and_then(special)
        .or_else(|| typed(logical, plain, mods).and_then(char_keysym))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shortcut {
    Fit,
    OneToOne,
    ZoomIn,
    ZoomOut,
    Follow,
    Bar,
    Stats,
    Quit,
    /// System shortcuts (⌘Tab, ⌘Space, …) to the desktop or to the Mac.
    Capture,
    /// The window full screen (macOS: its own Space) or not.
    FullScreen,
}

/// Ctrl+Alt (and nothing else) + key: glidecast's own.
pub fn shortcut(plain: &Key, mods: ModifiersState) -> Option<Shortcut> {
    if mods != ModifiersState::CONTROL | ModifiersState::ALT {
        return None;
    }
    if *plain == Key::Named(winit::keyboard::NamedKey::Enter) {
        return Some(Shortcut::FullScreen);
    }
    let Key::Character(s) = plain else {
        return None;
    };
    Some(match s.to_lowercase().as_str() {
        "0" => Shortcut::Fit,
        "1" => Shortcut::OneToOne,
        "=" | "+" => Shortcut::ZoomIn,
        "-" => Shortcut::ZoomOut,
        "f" => Shortcut::Follow,
        "b" => Shortcut::Bar,
        "s" => Shortcut::Stats,
        "q" => Shortcut::Quit,
        "k" => Shortcut::Capture,
        _ => return None,
    })
}

/// macOS event flags (CGEventFlags) the shortcut capture looks at.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub mod mac_flags {
    pub const CONTROL: u64 = 0x4_0000;
    pub const ALTERNATE: u64 = 0x8_0000;
    pub const COMMAND: u64 = 0x10_0000;
}

/// Whether a key (a macOS virtual key code, with its flags) is one the Mac would keep for
/// itself, to be sent to the desktop instead while the viewer is focused and capture is on:
/// anything with ⌘ (⌘Tab, ⌘Space, ⌘`, ⌘⇧3, …: niri's Mod), and ⌃ with an arrow or a digit
/// (Spaces, Mission Control). glidecast's own ⌃⌥ shortcuts stay local.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn system_shortcut(keycode: u16, flags: u64) -> bool {
    use mac_flags::*;
    if flags & COMMAND != 0 {
        return true;
    }
    if flags & CONTROL != 0 && flags & ALTERNATE == 0 {
        // Arrows (123–126) and the digit row (18–29, without 24 '=' and 27 '-').
        return matches!(keycode, 123..=126 | 18..=23 | 25 | 26 | 28 | 29);
    }
    false
}

/// Modifiers swapped or renamed on the way to the desktop, from `keys` in the config
/// directory: lines of `FROM = TO` (cmd, ctrl, alt, shift; `#` comments), e.g. `cmd = ctrl`
/// and `ctrl = cmd` for a desktop used with Ctrl where the Mac has ⌘. Applied to the keysyms
/// sent, left and right apart; glidecast's own shortcuts go by the keys as pressed.
///
/// And shortcuts turned into others: `cmd+v = shift+Insert` sends Shift+Insert (alone: the
/// modifiers held are let go around it, then held again) when ⌘V is pressed. For what a
/// desktop binding does that only a real keyboard triggers: niri runs its key bindings only
/// for real keyboards, never for a virtual one (glidecast's, wtype's), so a Mod+V binding
/// that pastes doesn't fire through glidecast; the keys file can do what it does instead.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Remap(Vec<(u32, u32)>, Vec<Chord>);

/// Modifier bits of a [`Chord`].
pub mod chord {
    pub const SUPER: u8 = 1;
    pub const CTRL: u8 = 2;
    pub const ALT: u8 = 4;
    pub const SHIFT: u8 = 8;
    /// Each bit's keysym (the left one).
    pub const KEYSYMS: [(u8, u32); 4] = [
        (SUPER, 0xFFEB),
        (CTRL, 0xFFE3),
        (ALT, 0xFFE9),
        (SHIFT, 0xFFE1),
    ];
}

/// A shortcut sent as another: modifiers (bits of [`chord`]) and a keysym, each side.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Chord {
    pub mods: u8,
    pub key: u32,
    pub to_mods: u8,
    pub to_key: u32,
}

/// A key's keysym by name in a `keys` file: one character, an X keysym name glidecast
/// knows, or a hex keysym (0x…).
fn key_named(name: &str) -> Option<u32> {
    let mut chars = name.chars();
    if let (Some(c), None) = (chars.next(), chars.next()) {
        let c = c.to_ascii_lowercase();
        return Some(if (c as u32) < 0x100 {
            c as u32
        } else {
            0x0100_0000 | c as u32
        });
    }
    if let Some(hex) = name.strip_prefix("0x") {
        return u32::from_str_radix(hex, 16).ok();
    }
    Some(match name.to_lowercase().as_str() {
        "insert" => 0xFF63,
        "delete" => 0xFFFF,
        "backspace" => 0xFF08,
        "return" | "enter" => 0xFF0D,
        "tab" => 0xFF09,
        "escape" | "esc" => 0xFF1B,
        "space" => 0x20,
        "home" => 0xFF50,
        "end" => 0xFF57,
        "page_up" | "pageup" => 0xFF55,
        "page_down" | "pagedown" => 0xFF56,
        "left" => 0xFF51,
        "up" => 0xFF52,
        "right" => 0xFF53,
        "down" => 0xFF54,
        f if f.starts_with('f') && f[1..].parse::<u32>().is_ok_and(|n| (1..=24).contains(&n)) => {
            0xFFBE + f[1..].parse::<u32>().unwrap() - 1
        }
        _ => return None,
    })
}

/// `cmd+shift+v`: the modifier bits and the key.
fn chord_named(text: &str) -> Result<(u8, u32), String> {
    let parts: Vec<&str> = text.split('+').map(str::trim).collect();
    let (key, mods) = parts.split_last().ok_or("empty shortcut")?;
    let mut bits = 0;
    for m in mods {
        bits |= match m.to_lowercase().as_str() {
            "cmd" | "command" | "super" | "mod" => chord::SUPER,
            "ctrl" | "control" => chord::CTRL,
            "alt" | "option" | "opt" => chord::ALT,
            "shift" => chord::SHIFT,
            other => return Err(format!("unknown modifier {other:?}")),
        };
    }
    let key = key_named(key).ok_or_else(|| format!("unknown key {key:?}"))?;
    Ok((bits, key))
}

impl Remap {
    pub fn parse(text: &str) -> Result<Remap, String> {
        let pair = |name: &str| -> Result<[u32; 2], String> {
            Ok(match name.trim().to_lowercase().as_str() {
                "cmd" | "command" | "super" | "mod" => [0xFFEB, 0xFFEC],
                "ctrl" | "control" => [0xFFE3, 0xFFE4],
                "alt" | "option" | "opt" => [0xFFE9, 0xFFEA],
                "shift" => [0xFFE1, 0xFFE2],
                other => return Err(format!("unknown modifier {other:?}")),
            })
        };
        let (mut map, mut chords) = (Vec::new(), Vec::new());
        for (n, line) in text.lines().enumerate() {
            let line = line.split('#').next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }
            let (from, to) = line
                .split_once('=')
                .ok_or_else(|| format!("line {}: expected FROM = TO", n + 1))?;
            if from.contains('+') || to.contains('+') {
                let ((mods, key), (to_mods, to_key)) = (
                    chord_named(from).map_err(|e| format!("line {}: {e}", n + 1))?,
                    chord_named(to).map_err(|e| format!("line {}: {e}", n + 1))?,
                );
                chords.push(Chord {
                    mods,
                    key,
                    to_mods,
                    to_key,
                });
                continue;
            }
            let (from, to) = (
                pair(from).map_err(|e| format!("line {}: {e}", n + 1))?,
                pair(to).map_err(|e| format!("line {}: {e}", n + 1))?,
            );
            map.push((from[0], to[0]));
            map.push((from[1], to[1]));
        }
        Ok(Remap(map, chords))
    }

    /// The shortcut to send instead when `key` is pressed with exactly `mods` held (bits of
    /// [`chord`]), if the keys file says.
    pub fn chord(&self, mods: u8, key: u32) -> Option<(u8, u32)> {
        let key = match key {
            0x41..=0x5A => key + 0x20, // a capital: the key's letter
            k => k,
        };
        self.1
            .iter()
            .find(|c| c.mods == mods && c.key == key)
            .map(|c| (c.to_mods, c.to_key))
    }

    /// The config directory's `keys` file, if there is one (an error in it is reported, and
    /// nothing remapped).
    pub fn load(dir: &std::path::Path) -> Remap {
        match std::fs::read_to_string(dir.join("keys")) {
            Ok(t) => Remap::parse(&t).unwrap_or_else(|e| {
                eprintln!(
                    "glidecast: {}: {e}; no keys remapped",
                    dir.join("keys").display()
                );
                Remap::default()
            }),
            Err(_) => Remap::default(),
        }
    }

    pub fn apply(&self, sym: u32) -> u32 {
        self.0
            .iter()
            .find(|(from, _)| *from == sym)
            .map_or(sym, |&(_, to)| to)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ch(s: &str) -> Key {
        Key::Character(s.into())
    }

    const NONE: ModifiersState = ModifiersState::empty();

    #[test]
    fn specials_and_modifiers() {
        assert_eq!(special(KeyCode::Enter), Some(0xFF0D));
        assert_eq!(special(KeyCode::F12), Some(0xFFC9));
        assert_eq!(special(KeyCode::SuperLeft), Some(0xFFEB));
        assert_eq!(special(KeyCode::AltRight), Some(0xFFEA));
        assert_eq!(special(KeyCode::KeyA), None);
    }

    #[test]
    fn characters() {
        assert_eq!(char_keysym('a'), Some(0x61));
        assert_eq!(char_keysym('é'), Some(0xE9));
        assert_eq!(char_keysym('€'), Some(0x0100_20AC));
        assert_eq!(char_keysym('\u{8}'), None);
        for c in ['a', 'é', 'ñ', '€', ' '] {
            assert_eq!(char_keysym(c).and_then(keysym_char), Some(c));
        }
        assert_eq!(keysym_char(0xFF0D), None);
    }

    #[test]
    fn shift_applies_alt_does_not() {
        let shift = ModifiersState::SHIFT;
        let alt = ModifiersState::ALT;
        assert_eq!(typed(&ch("A"), &ch("a"), shift), Some('A'));
        // ⌥A on a Mac types å; the desktop gets Alt + a.
        assert_eq!(typed(&ch("å"), &ch("a"), alt), Some('a'));
        assert_eq!(typed(&ch("Å"), &ch("a"), alt | shift), Some('A'));
        // With ⌘ or Ctrl, winit's logical key is already the unmodified character.
        assert_eq!(typed(&ch("q"), &ch("q"), ModifiersState::SUPER), Some('q'));
    }

    #[test]
    fn special_wins_over_character() {
        let sym = keysym(Some(KeyCode::Space), &ch(" "), &ch(" "), NONE);
        assert_eq!(sym, Some(0x20));
        let sym = keysym(Some(KeyCode::Enter), &ch("\r"), &ch("\r"), NONE);
        assert_eq!(sym, Some(0xFF0D));
        let sym = keysym(Some(KeyCode::KeyX), &Key::Dead(Some('`')), &ch("x"), NONE);
        assert_eq!(sym, None);
    }

    #[test]
    fn shortcuts_need_exactly_ctrl_alt() {
        let ca = ModifiersState::CONTROL | ModifiersState::ALT;
        assert_eq!(shortcut(&ch("0"), ca), Some(Shortcut::Fit));
        assert_eq!(shortcut(&ch("F"), ca), Some(Shortcut::Follow));
        assert_eq!(shortcut(&ch("q"), ca), Some(Shortcut::Quit));
        assert_eq!(shortcut(&ch("q"), ca | ModifiersState::SHIFT), None);
        assert_eq!(shortcut(&ch("q"), ModifiersState::SUPER), None);
        assert_eq!(shortcut(&ch("x"), ca), None);
        let enter = Key::Named(winit::keyboard::NamedKey::Enter);
        assert_eq!(shortcut(&enter, ca), Some(Shortcut::FullScreen));
        assert_eq!(shortcut(&enter, NONE), None);
    }

    #[test]
    fn system_shortcuts() {
        use mac_flags::*;
        assert!(system_shortcut(48, COMMAND)); // ⌘Tab
        assert!(system_shortcut(49, COMMAND)); // ⌘Space
        assert!(system_shortcut(20, COMMAND | 0x2_0000)); // ⌘⇧3
        assert!(system_shortcut(124, CONTROL)); // ⌃→
        assert!(system_shortcut(18, CONTROL)); // ⌃1
        assert!(!system_shortcut(124, CONTROL | ALTERNATE)); // ⌃⌥: glidecast's own
        assert!(!system_shortcut(29, CONTROL | ALTERNATE)); // ⌃⌥0: fit
        assert!(!system_shortcut(0, CONTROL)); // ⌃A: an ordinary key
        assert!(!system_shortcut(0, 0));
        assert!(!system_shortcut(24, CONTROL)); // ⌃=
    }

    #[test]
    fn remap() {
        let r = Remap::parse("# swap\ncmd = ctrl\nctrl = cmd # back\n\n").unwrap();
        assert_eq!(r.apply(0xFFEB), 0xFFE3);
        assert_eq!(r.apply(0xFFEC), 0xFFE4);
        assert_eq!(r.apply(0xFFE3), 0xFFEB);
        assert_eq!(r.apply(0x61), 0x61);
        assert!(Remap::parse("cmd ctrl").is_err());
        assert!(Remap::parse("cmd = hyper").is_err());
        assert_eq!(Remap::parse("").unwrap(), Remap::default());
    }

    #[test]
    fn composed_text_goes_as_the_character() {
        let none = ModifiersState::empty();
        let k = Some(KeyCode::KeyA);
        // A dead key (´) then a: the second key's text is á.
        assert_eq!(
            keysym_composed(
                Some(KeyCode::Quote),
                &Key::Dead(Some('´')),
                &ch("'"),
                None,
                none,
                false
            ),
            None
        );
        assert_eq!(
            keysym_composed(k, &ch("a"), &ch("a"), Some("á"), none, false),
            Some(0xE1)
        );
        // The Spanish layout's own ñ key.
        let n = Some(KeyCode::Semicolon);
        assert_eq!(
            keysym_composed(n, &ch("ñ"), &ch("ñ"), Some("ñ"), none, false),
            Some(0xF1)
        );
        // Right ⌥ composes (™ on ⌥2); left ⌥ is the desktop's Alt (Alt+2).
        let alt = ModifiersState::ALT;
        let two = Some(KeyCode::Digit2);
        assert_eq!(
            keysym_composed(two, &ch("™"), &ch("2"), Some("™"), alt, true),
            Some(0x0100_2122)
        );
        assert_eq!(
            keysym_composed(two, &ch("™"), &ch("2"), Some("™"), alt, false),
            Some(0x32)
        );
        // Ctrl or Super: a shortcut, the plain key.
        let c = ModifiersState::CONTROL;
        assert_eq!(
            keysym_composed(k, &ch("a"), &ch("a"), Some("\u{1}"), c, false),
            Some(0x61)
        );
        assert_eq!(
            keysym_composed(
                k,
                &ch("a"),
                &ch("a"),
                Some("a"),
                ModifiersState::SUPER,
                false
            ),
            Some(0x61)
        );
        // Specials win.
        let enter = Some(KeyCode::Enter);
        assert_eq!(
            keysym_composed(enter, &ch("\r"), &ch("\r"), Some("\r"), none, false),
            Some(0xFF0D)
        );
        // Shift's capitals and ü (dead ¨ then u).
        assert_eq!(
            keysym_composed(
                k,
                &ch("A"),
                &ch("a"),
                Some("A"),
                ModifiersState::SHIFT,
                false
            ),
            Some(0x41)
        );
        assert_eq!(
            keysym_composed(
                Some(KeyCode::KeyU),
                &ch("u"),
                &ch("u"),
                Some("ü"),
                none,
                false
            ),
            Some(0xFC)
        );
    }

    #[test]
    fn shortcuts_sent_as_others() {
        let r = Remap::parse(
            "cmd = ctrl\ncmd+c = ctrl+Insert\ncmd+v = shift+Insert # paste\ncmd+x = shift+Delete\ncmd+shift+t = ctrl+0x74",
        )
        .unwrap();
        assert_eq!(r.apply(0xFFEB), 0xFFE3);
        assert_eq!(
            r.chord(chord::SUPER, 'v' as u32),
            Some((chord::SHIFT, 0xFF63))
        );
        assert_eq!(
            r.chord(chord::SUPER, 'c' as u32),
            Some((chord::CTRL, 0xFF63))
        );
        assert_eq!(
            r.chord(chord::SUPER, 'x' as u32),
            Some((chord::SHIFT, 0xFFFF))
        );
        assert_eq!(
            r.chord(chord::SUPER | chord::SHIFT, 'T' as u32),
            Some((chord::CTRL, 0x74))
        );
        // Not with other modifiers held too, nor other keys.
        assert_eq!(r.chord(chord::SUPER | chord::SHIFT, 'v' as u32), None);
        assert_eq!(r.chord(chord::SUPER, 'b' as u32), None);
        assert!(Remap::parse("cmd+v = shift+Nope").is_err());
        assert!(Remap::parse("hyper+v = shift+Insert").is_err());
    }
}
