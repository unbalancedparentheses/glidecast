//! A keyboard of the kernel's own (uinput), for the keys niri must see as a real keyboard's:
//! niri runs its key bindings only for real keyboards (libinput devices), never for a
//! Wayland virtual keyboard (smithay hands those keys straight to the focused window), so
//! Mod shortcuts typed through the virtual keyboard never reach niri. A uinput device is a
//! real keyboard to every compositor on the machine: it is used only when the server
//! captures a physical output (the compositor reading the real input devices), never for a
//! headless or nested one (tests), and GLIDECAST_UINPUT=0 turns it off.
//!
//! Keys go as evdev codes, which the compositor reads through its own keymap: the server's
//! keymap (`--keymap`) must be the desktop's for the characters to come out right. What the
//! keymap lacks (accents on a us layout) still goes through the virtual keyboard, which can
//! carry a keymap of its own.

use std::fs::OpenOptions;
use std::io::Write;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::OpenOptionsExt;

use rustix::ioctl::{IntegerSetter, NoArg, Opcode, Setter, ioctl, opcode};

const EV_SYN: u16 = 0;
const EV_KEY: u16 = 1;
const SYN_REPORT: u16 = 0;
const BUS_VIRTUAL: u16 = 6;
/// Every key a keyboard has (KEY_ESC 1 to KEY_MICMUTE 248) and the rest of the first page.
const KEYS: std::ops::RangeInclusive<u16> = 1..=255;
pub const KEY_LEFTSHIFT: u32 = 42;

#[repr(C)]
struct InputId {
    bustype: u16,
    vendor: u16,
    product: u16,
    version: u16,
}

#[repr(C)]
struct Setup {
    id: InputId,
    name: [u8; 80],
    ff_effects_max: u32,
}

const UI_SET_EVBIT: Opcode = opcode::write::<i32>(b'U', 100);
const UI_SET_KEYBIT: Opcode = opcode::write::<i32>(b'U', 101);
const UI_DEV_SETUP: Opcode = opcode::write::<Setup>(b'U', 3);
const UI_DEV_CREATE: Opcode = opcode::none(b'U', 1);
const UI_DEV_DESTROY: Opcode = opcode::none(b'U', 2);

/// The kernel's input event, as written to the device: a time (ignored: the kernel stamps
/// it), type, code, value.
pub fn event(kind: u16, code: u16, value: i32) -> [u8; 24] {
    let mut e = [0u8; 24];
    e[16..18].copy_from_slice(&kind.to_ne_bytes());
    e[18..20].copy_from_slice(&code.to_ne_bytes());
    e[20..24].copy_from_slice(&value.to_ne_bytes());
    e
}

pub struct Uinput {
    fd: OwnedFd,
}

impl Uinput {
    /// A keyboard named `name`, made at `/dev/uinput` (or the error: no such device, or no
    /// permission: the uinput group).
    pub fn new(name: &str) -> Result<Uinput, String> {
        let f = OpenOptions::new()
            .write(true)
            .custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32)
            .open("/dev/uinput")
            .map_err(|e| format!("/dev/uinput: {e}"))?;
        let fd = OwnedFd::from(f);
        let err = |what: &str, e: rustix::io::Errno| format!("uinput {what}: {e}");
        unsafe {
            ioctl(
                fd.as_fd(),
                IntegerSetter::<UI_SET_EVBIT>::new_usize(EV_KEY as usize),
            )
            .map_err(|e| err("EV_KEY", e))?;
            for k in KEYS {
                ioctl(
                    fd.as_fd(),
                    IntegerSetter::<UI_SET_KEYBIT>::new_usize(k as usize),
                )
                .map_err(|e| err("key", e))?;
            }
            let mut setup = Setup {
                id: InputId {
                    bustype: BUS_VIRTUAL,
                    vendor: 0x1209,
                    product: 0x6763,
                    version: 1,
                },
                name: [0; 80],
                ff_effects_max: 0,
            };
            let n = name.len().min(79);
            setup.name[..n].copy_from_slice(&name.as_bytes()[..n]);
            ioctl(fd.as_fd(), Setter::<UI_DEV_SETUP, Setup>::new(setup))
                .map_err(|e| err("setup", e))?;
            ioctl(fd.as_fd(), NoArg::<UI_DEV_CREATE>::new()).map_err(|e| err("create", e))?;
        }
        Ok(Uinput { fd })
    }

    /// Key `code` (evdev) pressed or let go, at once.
    pub fn key(&self, code: u32, down: bool) {
        let Ok(code) = u16::try_from(code) else {
            return;
        };
        let mut b = Vec::with_capacity(48);
        b.extend_from_slice(&event(EV_KEY, code, i32::from(down)));
        b.extend_from_slice(&event(EV_SYN, SYN_REPORT, 0));
        let mut f = std::fs::File::from(self.fd.try_clone().expect("dup"));
        if let Err(e) = f.write_all(&b) {
            eprintln!("glidecast-server: uinput: {e}");
        }
    }

    /// Whether it can type `code`.
    pub fn has(code: u32) -> bool {
        u16::try_from(code).is_ok_and(|c| KEYS.contains(&c))
    }
}

impl Drop for Uinput {
    fn drop(&mut self) {
        unsafe {
            let _ = ioctl(self.fd.as_fd(), NoArg::<UI_DEV_DESTROY>::new());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_and_opcodes() {
        let e = event(EV_KEY, 30, 1);
        assert_eq!(&e[..16], &[0; 16]);
        assert_eq!(u16::from_ne_bytes([e[16], e[17]]), 1);
        assert_eq!(u16::from_ne_bytes([e[18], e[19]]), 30);
        assert_eq!(i32::from_ne_bytes([e[20], e[21], e[22], e[23]]), 1);
        // As <linux/uinput.h> has them.
        assert_eq!(UI_SET_EVBIT, 0x4004_5564);
        assert_eq!(UI_SET_KEYBIT, 0x4004_5565);
        assert_eq!(UI_DEV_SETUP, 0x405c_5503);
        assert_eq!(UI_DEV_CREATE, 0x5501);
        assert_eq!(UI_DEV_DESTROY, 0x5502);
        assert_eq!(std::mem::size_of::<Setup>(), 92);
    }

    /// A device made, a key typed, and the kernel's own event device for it read back. Only
    /// where /dev/uinput is usable and nothing reads it: a throwaway VM or container
    /// (scripts/test-uinput.sh), NEVER the desktop (its compositor would take the keys).
    #[test]
    #[ignore]
    fn typed_keys_come_out_of_the_kernel() {
        use std::io::Read;
        assert_eq!(
            std::env::var("GLIDECAST_UINPUT_TEST").as_deref(),
            Ok("throwaway"),
            "only in a throwaway machine: scripts/test-uinput.sh"
        );
        let u = Uinput::new("glidecast uinput test").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(300));
        // Its event device: /sys/class/input/eventN whose device is named so; a node for it
        // made here (a container's /dev doesn't get new ones).
        let ev = std::fs::read_dir("/sys/class/input")
            .unwrap()
            .flatten()
            .find(|e| {
                e.file_name().to_string_lossy().starts_with("event")
                    && std::fs::read_to_string(e.path().join("device/name"))
                        .is_ok_and(|n| n.trim() == "glidecast uinput test")
            })
            .expect("the device's event node");
        let dev = std::fs::read_to_string(ev.path().join("dev")).unwrap();
        let (major, minor) = dev.trim().split_once(':').unwrap();
        let node = std::env::temp_dir().join("glidecast-uinput-test-event");
        let _ = std::fs::remove_file(&node);
        rustix::fs::mknodat(
            rustix::fs::CWD,
            &node,
            rustix::fs::FileType::CharacterDevice,
            rustix::fs::Mode::from_raw_mode(0o600),
            rustix::fs::makedev(major.parse().unwrap(), minor.parse().unwrap()),
        )
        .unwrap();
        let mut r = std::fs::File::open(&node).unwrap();
        u.key(KEY_LEFTSHIFT, true);
        u.key(30, true); // KEY_A
        u.key(30, false);
        u.key(KEY_LEFTSHIFT, false);
        let mut keys = vec![];
        while keys.len() < 4 {
            let mut b = [0u8; 24];
            r.read_exact(&mut b).unwrap();
            let kind = u16::from_ne_bytes([b[16], b[17]]);
            let code = u16::from_ne_bytes([b[18], b[19]]);
            let value = i32::from_ne_bytes([b[20], b[21], b[22], b[23]]);
            if kind == EV_KEY {
                keys.push((code, value));
            }
        }
        assert_eq!(keys, vec![(42, 1), (30, 1), (30, 0), (42, 0)]);
        let _ = std::fs::remove_file(&node);
    }
}
