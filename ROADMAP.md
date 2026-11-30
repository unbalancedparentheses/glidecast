# Roadmap

Everything is measured against these targets:

| Measure | Target |
|---|---|
| Glass-to-glass latency on a LAN | p50 < 20 ms, p99 < 40 ms |
| Away from home | input-to-photon ≤ network RTT + 30 ms, no freezes |
| Scrolling | smooth at the client's refresh rate (up to 120 Hz) |
| Text | lossless within 200 ms of going still |
| Idle | < 10 kbit/s |

## Phase 0: the repository

- [x] Swift client history imported (`client-swift/`), licenses, README.
- [x] Rust workspace: `proto` (the viewport, for now) and `client`; `server` (Linux) comes
      with phase 3.
- [x] Port the client to Rust at parity with `client-swift/` (VNC backend, fit/zoom/pan,
      niri bar), then retire `client-swift/`. Portable: winit + wgpu, the Mac's own bits in
      `macos.rs`.
- [x] Nix flake (packages + dev shell) and CI building and testing the client on macOS and
      Linux (Nix, sandboxed) and Windows (cargo).
- [x] CI building the server on Linux (with the server).

## Phase 1: measure

- [x] Stats overlay (⌃⌥S): capture-to-screen latency over a ping-estimated clock offset, fps,
      bitrate, RTT, decode time, the server's capture and encode times.
- [x] A benchmark (`scripts/bench.sh`, [docs/benchmark.md](docs/benchmark.md)): typing, and
      a screen of text scrolling, into a throwaway headless sway, timed key to screen. Not
      glass to glass: no camera; the displays' own latency is left out on both sides.
- [ ] Baselines: VNC measured, over a WAN path (Tailscale direct, 7–40 ms RTT). Still to do:
      the home LAN, a phone hotspot, Moonlight + Sunshine; a camera for glass to glass.

## Phase 2: window-manager layer

- [ ] Adapter interface: workspaces, windows, geometry, focus, live events, actions.
- [ ] niri adapter over its event stream.
- [ ] Client bar, follow-focus and zoom-to-window on top of it.

## Phase 3: video, first version (replaces VNC on a LAN)

- [x] Server: wlr-screencopy capture into dmabufs on the compositor's GPU (no portal, no
      dialog), VAAPI HEVC through ffmpeg with no copies, damage-driven, QUIC datagrams
      (paced; keyframes on reliable streams), a still picture re-encoded to sharpen it.
- [x] Input over a reliable QUIC stream (virtual pointer/keyboard; keysyms mapped onto the
      server's keymap). Tested against a headless sway, not yet on the live niri session.
- [ ] Cursor as shape + position, drawn by the client. The protocol has it; niri 26.04 has
      no cursor capture (ext-image-copy-capture), so the client shows its own pointer.
- [x] Client: hardware decode (ffmpeg: VideoToolbox, VAAPI, D3D11VA), NV12 → RGB on the
      GPU, drawn the moment it is decoded, Mailbox/Immediate present.
- [ ] Client: VideoToolbox → Metal with no copies (IOSurface as a texture; today the picture
      is mapped and uploaded, and VideoToolbox's ~8 ms per frame is most of video's latency).
- [ ] Replace VNC as the default (after measuring on the home LAN).

## Phase 4: the viewport

- [ ] Client sends its viewport (region + scale); server crops and scales on the GPU to the
      client's pixel size.
- [ ] Overview stream of the whole desktop; local zoom/pan instant, refined by the viewport.
- [x] Damage-driven: no frame when nothing changed (wlr-screencopy `copy_with_damage`).

## Phase 5: sharp text

- [ ] Regions still for ~150 ms resent losslessly (zstd tiles) over the video.

## Phase 6: hostile networks

- [ ] Delay-based rate control (GCC-style). Today: pacing with loss-driven AIMD, capture
      held back while the link drains.
- [ ] FEC on video datagrams; reference-frame invalidation instead of keyframes on loss.
- [ ] Degrade overview first, then viewport fps, then resolution.
- [ ] Survive Wi-Fi changes and sleep (QUIC connection migration).

## Phase 7: window-manager native

- [ ] Viewport follows focus.
- [ ] Per-window streams, including windows scrolled off-screen; pin a remote window as its
      own client window.
- [ ] Attention-aware bitrate: focused window and cursor area first.
- [ ] Warm a workspace's stream on hover.

## Phase 8: beyond niri, beyond GPUs

- [ ] Software encode (x264 zerolatency / OpenH264) and a lossless tile mode for weak hosts.
- [ ] Adapters: sway/i3, Hyprland, KDE (KWin over D-Bus), GNOME (Shell extension).
- [ ] Input through libei (GNOME, KDE).
- [ ] Headless virtual outputs.

## Phase 9: public release

- [ ] Protocol spec (`docs/protocol.md`), packaging (Nix, Homebrew), docs, demo.

## Not now

Audio (maybe after phase 6), Windows or macOS hosts, browser clients, multi-user sessions.
