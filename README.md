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

Early. What runs today is the client (`crates/client`, Rust: winit + wgpu): a VNC viewer for
niri, fitted and zoomable, with a live bar of niri's workspaces and windows. It is the
baseline the video path has to beat. See [ROADMAP.md](ROADMAP.md).

The client runs on macOS (the primary target: trackpad pinch and double tap), Linux and
Windows (scrolling and keyboard shortcuts; no pinch, which winit has only on the Mac). The
server is Linux first; macOS and Windows servers are possible later behind the same
interfaces.

### Trying it

On the desktop, wayvnc listening on localhost:5900; then, from the client machine:

```sh
ssh -f -N -o ExitOnForwardFailure=yes -L 5901:localhost:5900 desktop
nix run github:unbalancedparentheses/glidecast -- --port 5901 --host desktop
```

`--host` is the ssh name of the desktop, for niri's event stream and actions (over its own
shared ssh connection). `GLIDECAST_DRY=1` only watches: no input reaches the desktop and no
niri actions run.

| | |
|---|---|
| pinch | zoom around the pointer |
| two-finger scroll | pans while zoomed in (⌥/Alt sends it to the desktop instead); fitted, it scrolls the desktop |
| two-finger double tap | zoom onto the window under the pointer; again, back to the whole desktop |
| ⌃⌥ (Ctrl+Alt) 0 / 1 / = / - | fit, one desktop pixel per point, zoom in, out |
| ⌃⌥F · ⌃⌥B · ⌃⌥Q | follow niri's focus while zoomed on a window · the bar · quit |
| the bar | a workspace: go there, fitted; a window: focus it, centre its column, zoom onto it |

Every other key goes to the desktop, ⌘ as Super (niri's Mod).

## Design, in brief

- **Server (Linux, Rust):** PipeWire capture through the screencast portal (an output, a
  region or a single window, zero-copy dmabuf), GPU crop/scale and encode (VAAPI, NVENC;
  x264/OpenH264 when there is no GPU), input through libei or the wlroots virtual
  pointer/keyboard, and a window-manager adapter (niri first).
- **Client (Rust; macOS first, Linux and Windows too):** hardware decode (VideoToolbox to
  Metal on the Mac) behind a small per-OS interface, presented on the next
  refresh with no buffering; the cursor drawn locally; trackpad zoom and pan.
- **Transport:** QUIC. Video in unreliable datagrams with forward error correction; input,
  viewport, window-manager events and lossless tiles on independent reliable streams;
  delay-based rate control (after WebRTC's GCC). It runs over any network; Tailscale or
  another WireGuard tunnel is the intended setup.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT) at your option.
