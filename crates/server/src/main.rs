//! glidecast's server: streams a Wayland output (niri; any compositor with wlr-screencopy)
//! to a glidecast client as GPU-encoded video over QUIC, and injects the client's input.
//! Linux only. See docs/protocol.md.
//!
//!   glidecast-server [options]          serve (one client at a time)
//!   glidecast-server pair               show a PIN for two minutes: `glidecast --pair HOST` on
//!                                       the client, with it, lets that client in
//!   glidecast-server allow FINGERPRINT  let a client in (its `glidecast --fingerprint-self`)
//!   glidecast-server fingerprint        this server's fingerprint, for clients to pin
//!   glidecast-server window-probe ID [SECONDS]  capture niri window ID for a while, say how
//!                                       often frames came (no pixels kept; the cast is
//!                                       stopped after)
//!
//! Options:
//!   --listen ADDR:PORT   where to listen (default [::]:7420; better the Tailscale address)
//!   --output NAME        which output (default: the first)
//!   --device PATH        render node to capture and encode on (default: the compositor's)
//!   --codec hevc|h264|av1  (default hevc; H.264 on AMD stops at 4096 pixels wide; AV1
//!                        measured worse here)
//!   --rc vbr|cqp|qvbr    rate control (default vbr: a bitrate that follows the link, from
//!                        --bitrate up, never spending bits past the quality of --qp; cqp:
//!                        --qp, no bitrate; qvbr: Mesa's quality-defined VBR, measured worse)
//!   --bitrate KBPS       the least the bitrate goes to (default 10000)
//!   --qp N               the best quality VBR spends bits on (its QP floor), or cqp's QP
//!                        (default 24; lower is better)
//!   --fps N              at most N frames a second (default 120)
//!   --gop N              frames between unrequested keyframes (default 0: none, only when
//!                        a client asks)
//!   --rate MBPS          pacing to start at (default 10; it adapts to losses)
//!   --max-rate MBPS      the most it paces up to (default 100); the encoder's bitrate
//!                        follows the pacing (60% of it), from --bitrate up, under the
//!                        client's cap if it set one (its data saver)
//!   --refine N           re-encode a still picture N times to sharpen it (default 3)
//!   --reliable WHICH     frames sent on reliable streams: none, keyframes (default), all
//!   --shm                capture to shared memory instead of dmabufs
//!   --keymap LAYOUT[:VARIANT]  the virtual keyboard's layout (default us)
//!   --view-only          inject no input
//!   --wake-display       when the display powers off (an idle daemon) while a client is
//!                        connected, power it on again (niri); otherwise the client says
//!                        it is off, and any input from it wakes it (niri wakes on input)

#[cfg(target_os = "linux")]
mod capture;
#[cfg(target_os = "linux")]
mod cast;
#[cfg(target_os = "linux")]
mod clipboard;
#[cfg(target_os = "linux")]
mod clock;
#[cfg(target_os = "linux")]
mod degrade;
#[cfg(target_os = "linux")]
mod display;
#[cfg(target_os = "linux")]
mod encode;
#[cfg(target_os = "linux")]
mod host;
#[cfg(target_os = "linux")]
mod input;
#[cfg(target_os = "linux")]
mod notify;
#[cfg(target_os = "linux")]
mod pace;
#[cfg(target_os = "linux")]
mod place;
#[cfg(target_os = "linux")]
mod session;
#[cfg(target_os = "linux")]
mod tiles;
#[cfg(target_os = "linux")]
mod uinput;
#[cfg(target_os = "linux")]
mod windows;
#[cfg(target_os = "linux")]
mod wl;
#[cfg(target_os = "linux")]
mod wm;

#[cfg(target_os = "linux")]
fn main() {
    session::main();
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("glidecast-server runs on Linux only");
    std::process::exit(1);
}
