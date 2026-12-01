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
}

/// Ctrl+Alt (and nothing else) + key: glidecast's own.
pub fn shortcut(plain: &Key, mods: ModifiersState) -> Option<Shortcut> {
    if mods != ModifiersState::CONTROL | ModifiersState::ALT {
        return None;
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
        _ => return None,
    })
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
    }
}
