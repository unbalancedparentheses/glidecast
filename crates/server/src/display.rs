//! The captured output's display power: an idle daemon (swayidle's `niri msg action
//! power-off-monitors`) turns the monitors off, and niri then stops sending frame callbacks
//! to windows, so they stop drawing and the capture shows a frozen picture. The kernel says
//! whether a connector's display is on (`/sys/class/drm/cardN-NAME/dpms`, "On" or "Off");
//! the server reads it once a second and tells the client, which says so instead of showing
//! a silent freeze. niri powers the monitors on at any input, the client's included (its
//! virtual keyboard and pointer count), so a key or a pointer move wakes it; `--wake-display`
//! also powers it on as soon as it goes off while a client is connected.
//!
//! GLIDECAST_DPMS_FILE=PATH reads that file instead (tests: a headless output has no
//! connector).

use std::path::{Path, PathBuf};

pub struct Power(PathBuf);

impl Power {
    /// The connector of the output named `output` (DP-1, HDMI-A-1, …), if the kernel has one.
    pub fn find(output: &str) -> Option<Power> {
        if let Some(p) = std::env::var_os("GLIDECAST_DPMS_FILE") {
            return Some(Power(p.into()));
        }
        connector(Path::new("/sys/class/drm"), output).map(Power)
    }

    /// Whether `output` is a connector of a GPU here (a real display, so the compositor
    /// capturing it is the one reading the real input devices), not a headless or nested
    /// compositor's own. Never from GLIDECAST_DPMS_FILE.
    pub fn physical(output: &str) -> bool {
        connector(Path::new("/sys/class/drm"), output).is_some()
    }

    /// The display is off.
    pub fn off(&self) -> bool {
        std::fs::read_to_string(&self.0).is_ok_and(|s| s.trim() == "Off")
    }
}

/// `DIR/cardN-OUTPUT/dpms`, for the card that has that connector.
fn connector(dir: &Path, output: &str) -> Option<PathBuf> {
    let suffix = format!("-{output}");
    std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter(|e| {
            let n = e.file_name();
            let n = n.to_string_lossy();
            n.starts_with("card") && n.ends_with(&suffix)
        })
        .map(|e| e.path().join("dpms"))
        .find(|p| p.exists())
}

/// Power the monitors on through niri's socket (the compositor captured), if it has one.
pub async fn wake() {
    let Some(sock) = crate::wm::socket() else {
        return;
    };
    let reply = crate::wm::Requests::new(sock)
        .ask(r#"{"Action":{"PowerOnMonitors":{}}}"#)
        .await;
    eprintln!("glidecast-server: powering the display on: {reply}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_connector() {
        let d = std::env::temp_dir().join(format!("glidecast-dpms-{}", std::process::id()));
        for c in ["card0-DP-1", "card1-DP-10", "card1-HDMI-A-1"] {
            std::fs::create_dir_all(d.join(c)).unwrap();
            std::fs::write(d.join(c).join("dpms"), "On\n").unwrap();
        }
        std::fs::write(d.join("card1-DP-10/dpms"), "Off\n").unwrap();
        let p = connector(&d, "DP-10").unwrap();
        assert!(p.ends_with("card1-DP-10/dpms"));
        assert!(Power(p).off());
        assert!(!Power(connector(&d, "DP-1").unwrap()).off());
        assert!(connector(&d, "HEADLESS-1").is_none());
        std::fs::remove_dir_all(&d).unwrap();
    }
}
