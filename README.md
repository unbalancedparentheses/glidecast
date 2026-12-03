# glidecast

**A remote desktop where the viewer decides what is streamed.**

Your laptop tells the Linux desktop which part of the screen it is looking at, and at what
size. The desktop captures just that, encodes it on its GPU and sends it over QUIC. Zooming
and panning are instant on your side, text that stops moving becomes pixel-exact, and a bar
of the window manager's workspaces and windows lets you jump instead of hunting.

It is built for desktops much bigger than the screen you view them from: a 5120×1440
ultrawide, several monitors, or a [niri](https://github.com/YaLTeR/niri) strip that scrolls
sideways forever, seen from a MacBook.

## Why

- **Only what you look at, at your size.** A laptop window over a 5120-pixel desktop gets a
  laptop window's worth of pixels: about half the bandwidth of streaming the whole monitor,
  and a faster encode.
- **Sharp text, little bandwidth.** Video for what moves; regions still for 150 ms are resent
  as exact pixels (palette + zstd, with a memory of what was already sent). A terminal costs
  0.1–0.6 Mbit/s.
- **Knows your window manager.** Workspaces and windows in a bar; click one to go there and
  zoom onto it. Your view follows focus if you want it to.

| | glidecast | Moonlight / Sunshine | RustDesk | VNC |
|---|---|---|---|---|
| Hardware video, low latency over UDP | yes | yes | yes | no |
| Text pixel-exact when still | yes | no | no | yes, always (slow) |
| Streams only the viewport, at your size | **yes** | no | no | no |
| Live overview, instant local zoom and pan | **yes** | no | no | no |
| Window-manager aware (workspaces, windows) | **yes** | no | no | no |
| Mature, many platforms | not yet | yes | yes | yes |

## Requirements

- **Desktop (server):** Linux with a Wayland compositor that has `wlr-screencopy` and the
  virtual pointer/keyboard protocols (niri, sway, Hyprland, river, …), and a GPU with VAAPI
  encoding (AMD or Intel; tested on a Radeon RX 9060 XT). The bar needs niri for now, and
  single windows niri's screencast service (built in by default) and PipeWire (1.4.8 or
  later for the pointer in them).
- **Viewer (client):** macOS is the main target (trackpad pinch, double tap, ProMotion,
  hardware decode with VideoToolbox). Linux and Windows build and run, without pinch.
- **Network:** anything; a Tailscale or other WireGuard tunnel between the two is the
  intended setup.

## Quick start

With Nix (flakes):

```sh
# on the viewer: its identity, to authorise
nix run github:unbalancedparentheses/glidecast -- --fingerprint-self

# on the desktop, inside the graphical session
nix shell github:unbalancedparentheses/glidecast#server
glidecast-server allow FINGERPRINT
glidecast-server --listen 100.x.y.z:7420      # its Tailscale address; UDP 7420

# on the viewer
nix run github:unbalancedparentheses/glidecast -- --video desktop
```

On the Mac, the package is also an app: `nix build github:unbalancedparentheses/glidecast`
gives `result/Applications/Glidecast.app` (the same client, in the Dock, with an icon).
Started with no arguments, from Spotlight or the Dock, it connects to the server it
connected to last (`~/.config/glidecast/last_server`, written by every connection, also
`glidecast --video HOST` from a terminal); the first time, to the one server found, or one
picked from a list. Copy it into `~/Applications` (Spotlight skips links into
`/nix/store`) and sign it with a certificate of your own, so that permissions given to it
(Accessibility, for the system shortcuts) survive upgrades: macOS ties them to the
signature, and the package's is ad hoc, new with every build:

```sh
cp -R result/Applications/Glidecast.app ~/Applications/ && chmod -R u+w ~/Applications/Glidecast.app
codesign --force --sign "YOUR CODE SIGNING CERTIFICATE" ~/Applications/Glidecast.app
```

Or pair with a PIN instead of copying the fingerprint: `glidecast-server pair` on the
desktop shows one for two minutes (with the server running), and `glidecast --pair desktop`
on the viewer asks for it; both remember each other (the server in
`authorized_clients.paired`, beside a Home Manager `authorized_clients` that stays
read-only). `glidecast` with no arguments lists the servers on the tailnet and those it
knows, to pick one. A server tells the viewer its Ethernet address: `glidecast --wake
desktop` sends Wake-on-LAN, and so does connecting to a remembered server that doesn't
answer (on the same LAN; from elsewhere, `GLIDECAST_WAKE_CMD='ssh pi wakeonlan {mac}'`
through a device that stays on there).

The viewer trusts the server's fingerprint the first time and remembers it
(`~/.config/glidecast/known_servers`); `--fingerprint HEX` pins it instead. To run the
server as a service, the flake has a Home Manager module:

```nix
imports = [ glidecast.homeManagerModules.default ];
services.glidecast-server = {
  enable = true;
  listen = "100.x.y.z:7420";
  authorizedClients = [ "FINGERPRINT" ];
};
```

Open UDP 7420 on the tunnel's interface only.

## Using it

| | |
|---|---|
| pinch | zoom around the pointer |
| two-finger scroll | scrolls the window under the pointer, zoomed or not; zoomed, ⌥ + scroll pans |
| sideways swipe, fitted | drags niri's strip under the fingers (as niri's Mod + middle-button drag), drawn at once and settling on a column; with a server that can't, a column at a time (niri: bind `Mod+WheelScrollLeft/Right` to `focus-column-left/right`) |
| two-finger double tap | zoom onto the window under the pointer; again, back to the whole desktop |
| ⌃⌥ 0 · 1 · = · - | fit · one desktop pixel per point · zoom in · zoom out |
| ⌃⌥ F · B · S · Q | follow niri's focus · the bar · stats · quit |
| ⌃⌥ ↩ | full screen (the Mac's own, a Space of its own; also the green button) |
| ⌃⌥ K | system shortcuts (⌘Tab, ⌘Space, ⌘\`, ⌃→, …) to the desktop or to the Mac; on by default once allowed (below) |
| the bar | a workspace: go there; a window: focus it, centre its column, zoom onto it; right click on a window: that window in a Mac window of its own |

**Single windows.** A right click on a window in the bar, or `glidecast --window "TITLE, APP
ID OR NIRI ID"` (several `--window`s for several; alone, without the desktop's window unless
`--desktop`), shows a niri window in a Mac window of its own, from a stream of its own: niri
casts the window wherever it is, on screen, scrolled off the strip or on another workspace.
Focusing the Mac window has niri focus the window, so keys go to it; resizing it sets the
window's width (it stays where it is in its column) and the Mac window takes the height niri
gives it. A window niri isn't showing repaints about once a second (niri throttles hidden
windows) until it is shown. The pointer works in it, tiled or floating, while it is the
focused Mac window: the server finds where niri shows the window from its cast (where niri
says the pointer is in the window's picture), and a click on a window that isn't on screen
has niri bring it on first. The Mac window closes with the window.

Every other key goes to the desktop, ⌘ as Super (niri's Mod), as the character the Mac's
layout types: dead keys and the layout's own letters arrive composed (´ then a is á; a
Spanish layout's ñ, ¿, ¡), right ⌥ composes as on the Mac (™, and the US layout's ⌥e a = á)
while left ⌥ is the desktop's Alt (`GLIDECAST_RIGHT_OPTION=alt` makes both Alt). The desktop
types any character whatever its keyboard layout: one its keymap lacks gets a key of its own
in the virtual keyboard's keymap (as wtype does). Typed into a terminal, a
character shows at once at the cursor, light and underlined, until the desktop's own picture
of it arrives (mosh-style prediction, learned from the echoes; `GLIDECAST_PREDICT=0` turns it
off). Shortcuts macOS keeps for
itself (⌘Tab, ⌘Space, ⌘\`, ⌘⇧3, ⌃ with an arrow or a digit) reach the desktop too once
glidecast is allowed in System Settings › Privacy & Security › Accessibility (⌃⌥K asks for
it; without it they stay the Mac's): an event tap takes them only while the glidecast window
is the focused one, and the title says so. Modifiers can be renamed on the way in a `keys`
file in the config directory (`~/.config/glidecast`), lines
of `FROM = TO` (cmd, ctrl, alt, shift), e.g. `cmd = ctrl` and `ctrl = cmd`; and shortcuts
sent as others, e.g. `cmd+c = ctrl+Insert`, `cmd+v = shift+Insert`, `cmd+x = shift+Delete`
(the modifiers held are let go around it). niri runs its key bindings only for real
keyboards, never for a Wayland virtual one: the server types on a uinput keyboard of its own
when it can (access to `/dev/uinput`: on NixOS `hardware.uinput.enable` and the `uinput`
group; the log says which it uses), so every Mod shortcut works; without it, the keys file
can do what a Mod+V binding would. The server's `--keymap` must then be the desktop's
layout (us by default). The clipboard goes both ways
while connected (text and images). Notifications posted on the desktop (an agent finishing, a build, a chat) show on the Mac
while the viewer isn't the focused window: hidden, in another Space, behind other windows.
The server watches the desktop's session bus beside its own notification daemon, which
keeps showing them there too; bursts are coalesced. Clicking one brings the viewer to the
front and focuses the window it came from (terminals, and programs inside tmux in them).
In Glidecast.app they are the Mac's own notifications (macOS asks once to allow them;
`glidecast --notify-test` shows one); the plain binary shows them through `osascript`,
without the click. `GLIDECAST_NOTIFY=0` turns them off. The window title shows the version and commit
(`glidecast --version`). `GLIDECAST_DRY=1` only watches: no input, no window-manager actions.

Server options worth knowing: `--bitrate KBPS` (the floor, 10000), `--max-rate MBPS` (100),
`--qp N` (24: the best quality the bitrate is spent on; keyframes and still screens stay
small on a fast link),
`--fps N` (120, capped by the viewer's display), `--view-only`, `--wake-display` (power
the desk monitor on again when an idle daemon turns it off while a client is connected;
otherwise the viewer says the display is off, and a key or a pointer move wakes it), `--keymap LAYOUT[:VARIANT]`.

## Status

Early, and in daily use on one niri desktop from one MacBook. What works: capture, hardware
encode and decode, the viewport and overview streams, single windows, lossless text, the
niri bar and actions, input, clipboard, the desktop's notifications, a Mac app, reconnecting after sleep or a network change, and stats (⌃⌥S).

On a metered network (a phone's hotspot, Low Data Mode) the Mac caps the video at 4 Mbit/s
(`GLIDECAST_MAX_KBPS` sets a cap, `GLIDECAST_DATA_SAVER=0` turns it off).

A workspace come back to shows at once from a picture cache (each side keeps the last exact
picture of the workspaces left), and a sideways swipe drags niri's strip, drawn under the
fingers at once. Single windows come in Mac windows of their own, the pointer in them. Lost
datagrams are asked for again, or rebuilt from parity when the round trip is long, instead of
costing a keyframe; on a link too weak for the picture the overview goes first, then the frame
rate, then the resolution; motion nobody is driving (a spinner, a clock) runs at 30 fps. Next,
in order: more quality around the pointer and the focused window, and adapters for sway and
Hyprland. See [ROADMAP.md](ROADMAP.md).

## Numbers

Measured on the setup above (details and method in [docs/benchmark.md](docs/benchmark.md)):

| | |
|---|---|
| Key to screen, a few ms of network | ~14–18 ms |
| Capture on the desktop to the Mac's screen | ~11–15 ms on a 5 ms path |
| Scrolling a screen of text, key to screen | ~23 ms (VNC: 400–500 ms) |
| Bandwidth fitted, text changing everywhere | ~7.8 Mbit/s (whole monitor: ~17) |
| A terminal: typing / output / idle | 0.64 / 0.13 / ~0 Mbit/s |
| Still text to pixel-exact | ~156 ms |
| Typing with 5% loss at 30 ms, key to frame p99 | 436 → 52–77 ms (repair) |

## How it works

- **Server (Linux, Rust):** wlr-screencopy into dmabufs on the compositor's GPU, damage-driven;
  crop and scale to the viewer's viewport on the GPU, HEVC with VAAPI (no copies); lossless
  tiles for still regions; input through the virtual pointer and keyboard; niri over its IPC
  socket.
- **Client (Rust: winit + wgpu):** VideoToolbox decoding straight into Metal textures on the
  Mac (ffmpeg elsewhere), drawn the moment a picture is decoded; the desktop kept as one
  texture that the viewport, overview and tiles each paint into, so zoom and pan never wait.
- **Transport:** QUIC (quinn). Video as paced datagrams (lost ones asked for again, or
  rebuilt from parity on a long round trip) with keyframes on reliable streams,
  input as redundant datagrams, control, tiles and clipboard on their own streams; the
  bitrate follows the link. Specified in [docs/protocol.md](docs/protocol.md).

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT) at your option.
