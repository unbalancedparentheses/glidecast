# glidecast

**A map of your desktop, not a monitor cable: stream what you look at, glide over the rest.**

Remote desktops stream whole monitors at a fixed size. That falls apart when the desktop is
much bigger than the screen you view it from: a 5120×1440 ultrawide, three monitors, or a
[niri](https://github.com/YaLTeR/niri) strip that scrolls sideways forever, seen from a laptop.

glidecast turns it around: **the viewer decides what is streamed.** Your client tells the
Linux desktop which part it is looking at and at what size. The desktop captures and encodes
just that, on its GPU, and sends it over QUIC. Zooming and panning happen instantly on your
side, from a cheap live overview of everything. What stops moving sharpens to lossless. And
because glidecast talks to the window manager, you jump to workspaces and windows instead of
hunting for them.

## What makes it different

Each idea exists somewhere; nothing puts them together, built around the viewport:

| | glidecast | Moonlight / Parsec | Teradici, Citrix, Amazon DCV | VNC |
|---|---|---|---|---|
| Hardware video, low latency over UDP | yes | yes | yes | no |
| Text sharpens to lossless when still | yes | no (Parsec: paid 4:4:4) | yes | always lossless, slow |
| Streams only the viewport, at your size | **yes** | no | no | no |
| Live overview, instant local zoom and pan | **yes** | no | no | no |
| Window-manager aware (workspaces, windows, focus) | **yes** | no | no | no |
| Single windows, even off-screen, as their own streams | yes | no | Citrix (apps) | no |
| Open source | yes | Moonlight/Sunshine | no | yes |

## Status

Early, and working end to end. The client (`crates/client`, Rust: winit + wgpu) shows the
desktop fitted and zoomable, with a live bar of niri's workspaces and windows, from one of two
sources:

- **Video** (`--video HOST`): `glidecast-server` (`crates/server`, Linux) captures the output
  with wlr-screencopy into dmabufs on the compositor's GPU, encodes HEVC with VAAPI (no
  copies), and sends it over QUIC; the client decodes in hardware (VideoToolbox on the Mac)
  and draws each picture the moment it is decoded. Input goes back as keysyms and pointer
  events, injected through the virtual keyboard and pointer protocols. The protocol is in
  [docs/protocol.md](docs/protocol.md).
- **VNC** (the default, for now): wayvnc on the desktop, through an ssh tunnel. It is the
  baseline the video path is measured against ([docs/benchmark.md](docs/benchmark.md)):
  slightly quicker for a key typed into a still screen, hopeless once a whole screen changes.

The client runs on macOS (the primary target: trackpad pinch and double tap), Linux and
Windows (scrolling and keyboard shortcuts; no pinch, which winit has only on the Mac). The
server is Linux only, for compositors with wlr-screencopy and the virtual input protocols
(niri, sway, Hyprland, …).

### Trying it: video

On the desktop, in the graphical session (`WAYLAND_DISPLAY` set), the server; from the client,
its fingerprint (the server must know a client before letting it in, see docs/protocol.md):

```sh
# client
glidecast --fingerprint-self
# desktop
glidecast-server allow FINGERPRINT-FROM-ABOVE
glidecast-server --listen 100.x.y.z:7420       # its Tailscale address; UDP 7420
# client
glidecast --video desktop                      # port 7420 unless given
```

The first connection trusts the server's fingerprint and remembers it (`known_servers`);
`--fingerprint` pins it instead. As a service: the flake's `homeManagerModules.default`
(`services.glidecast-server`), a systemd user unit in the graphical session.

Server options worth knowing: `--bitrate KBPS` (default 10000, variable; the least it
encodes at, rising with what the link carries up to `--max-rate`, 100 Mbit/s), `--fps` (120),
`--reliable keyframes|all|none` (which frames go on reliable QUIC streams; `all` for lossy
links), `--view-only`. `glidecast-probe HOST:PORT SECONDS` is a headless client for testing.

### Trying it: VNC

On the desktop, wayvnc listening on localhost:5900; then, from the client machine:

```sh
ssh -f -N -o ExitOnForwardFailure=yes -L 5901:localhost:5900 desktop
nix run github:unbalancedparentheses/glidecast -- --port 5901 --host desktop
```

### Using it

`--host` is the ssh name of the desktop, for niri's event stream and actions (over its own
shared ssh connection). `GLIDECAST_DRY=1` only watches: no input reaches the desktop and no
niri actions run.

| | |
|---|---|
| pinch | zoom around the pointer |
| two-finger scroll | scrolls the desktop, fitted or zoomed onto a window (⌥/Alt pans); zoomed anywhere else, pans (⌥/Alt scrolls the desktop). Fitted, a sideways swipe moves along niri's strip, a column at a time (niri binds Mod+WheelScrollLeft/Right) |
| two-finger double tap | zoom onto the window under the pointer; again, back to the whole desktop |
| ⌃⌥ (Ctrl+Alt) 0 / 1 / = / - | fit, one desktop pixel per point, zoom in, out |
| ⌃⌥F · ⌃⌥B · ⌃⌥S · ⌃⌥Q | follow niri's focus while zoomed on a window · the bar · stats · quit |
| the bar | a workspace: go there, fitted; a window: focus it, centre its column, zoom onto it |

Every other key goes to the desktop, ⌘ as Super (niri's Mod). The stats overlay (⌃⌥S, or
`GLIDECAST_STATS=1`) shows capture-to-screen latency (video), frame rate, bitrate, round
trip, decode time and the server's capture and encode times.

Over video, the clipboard goes both ways (text and PNG images; macOS client): a copy on the
Mac becomes the desktop's selection, and one on the desktop the Mac's, while connected (or
reconnecting), never echoed back. It works next to clipsync: a copy that arrives twice is
the same content, taken once. `GLIDECAST_CLIPBOARD=0` turns it off (docs/protocol.md).

## Design, in brief

- **Server (Linux, Rust):** capture of an output (wlr-screencopy today; the portal and
  PipeWire for single windows and other compositors later), zero-copy dmabuf, GPU
  crop/scale and encode (VAAPI today; NVENC, and x264/OpenH264 when there is no GPU, later),
  input through the wlroots virtual pointer/keyboard (libei later), and a window-manager
  adapter (niri first).
- **Client (Rust; macOS first, Linux and Windows too):** hardware decode (VideoToolbox to
  Metal on the Mac) behind a small per-OS interface, presented on the next
  refresh with no buffering; the cursor drawn locally; trackpad zoom and pan.
- **Transport:** QUIC. Video in unreliable datagrams (paced), keyframes on reliable streams,
  forward error correction later; input, viewport, window-manager events and lossless tiles
  on independent reliable streams; delay-based rate control (after WebRTC's GCC) later. It runs over any network; Tailscale or
  another WireGuard tunnel is the intended setup.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT) at your option.
