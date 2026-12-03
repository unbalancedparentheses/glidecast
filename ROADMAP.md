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
- [x] niri through the glidecast connection (video): actions as one message to niri's socket
      on the server (allowlisted), its events on a stream of their own; bar clicks ~155 →
      46 ms before niri acts. ssh stays for VNC.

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
- [x] Client: VideoToolbox → Metal with no copies: our own VTDecompressionSession (real
      time), its IOSurface's planes sampled as Metal textures. 5.6 → 3.3 ms a frame at typing
      pace, and no upload (docs/benchmark.md).
- [x] Replace VNC: the client's VNC backend is gone (rfb.rs, zrle.rs, `--port`); video is
      the only path, niri through the server (ssh only as a fallback).

## Phase 3½: the latency pipeline

What game streaming does (Parsec, Moonlight, GeForce Now): the stages overlap instead of
adding up.

- [x] Real-time decode, IOSurface straight into Metal (above). What is left is the
      decoder's own wake-up after a pause (~1.9 ms over a busy decoder's 1.4 ms).
- [x] 120 Hz on ProMotion (a display link asking for it around activity); each frame
      presented the moment it's decoded. The client now measures when frames reach the panel
      (`presentedTime`): the Mac's compositing is 6–11 ms of every frame. The link's effect
      on an otherwise idle Mac is not measured yet.
- [x] Capture timed to the compositor's frames, not to a timer of ours: it already was
      (`copy_with_damage` always outstanding); the 60 fps cap was what held frames back
      (fast typing 8.9 → 3.4 ms key to encoded frame). Now 120 fps, and the next copy is
      requested before the current frame is encoded.
- [ ] Slices: each frame encoded, sent and decoded in pieces, overlapping. Not through
      VAAPI: it returns the coded frame only when all of it is done (a 1080p frame takes
      ~2 ms, 5120×1440 ~5 ms; that is all slicing could save).
- [ ] Intra refresh instead of keyframes: no frame is ever big. The RX 9060 XT and Mesa
      support rolling intra refresh, ffmpeg's `hevc_vaapi` doesn't expose it, and
      `max_frame_size` doesn't cap a keyframe (docs/benchmark.md): needs our own libva
      encoder. Done meanwhile: no periodic keyframes (`--gop 0`), only requested ones.
- [x] Input as datagrams, each repeating the last few events (no head-of-line blocking):
      sequence-numbered, deduplicated on the server, the last one repeated at 5/20/60 ms (now up to 1 s);
      at 10% loss p95 30.7 → 10.0 ms key to encoded frame.
- [ ] The overlay says whether the path is direct or relayed (Tailscale DERP): a relay adds
      more latency than everything above saves.

## Phase 4: the viewport

- [x] Client sends its viewport (region + scale); server crops and scales on the GPU to the
      client's pixel size (VAAPI crop + scale before encode, no copies). Fitted at the Mac's
      size: half the bitrate and encode of the full 5120×1440 (docs/benchmark.md).
- [x] Overview stream of the whole desktop (stream 1: ~1280×360, ≤10 fps, ~1 Mbit/s, only
      while the view is part of the desktop), drawn under the viewport's picture: zooming out
      and panning show what lies outside as it is now (≤~100 ms old), blurred until the
      viewport's own picture comes. ~0.4 Mbit/s measured with text changing all over.
- [x] A client cache of every workspace's last picture (as RDP caches bitmaps): going back
      to one shows it at once (its exact tiles, over niri's animation, until it ends), and
      only what changed since is sent (docs/protocol.md, feature bit 64). A throwaway nested
      niri, 12 switches: the cached picture up 8 ms after niri's action, settled 364 ms
      after (the animation), tiles sent 6 630 → 527, exact in the end. Not yet: windows
      (only workspaces), the live desktop, and a link where it matters (the video still
      sends the animation).
- [x] Damage-driven: no frame when nothing changed (wlr-screencopy `copy_with_damage`).

## Phase 5: sharp text

- [x] Regions still for ~150 ms resent losslessly (zstd tiles) over the video: 64×64 tiles,
      palette or raw, one zstd stream with a long window; damage per frame decides which
      tiles the client drops. Pixel-exact 156 ms after the last change, 0.03–0.06 Mbit/s on
      terminal workloads, and the video's own bits halve without refinements
      (docs/benchmark.md).
- [x] Scrolled text stays exact (xpra's scroll encoding, RDP's SurfaceToSurface): the server
      finds the shift against its copy of the client's tiles and tells the client to move
      them (`TileCopy`), each kept tile checked pixel for pixel; tiles damaged without
      changing (whole-window repaints) are kept the same way. A screen of text scrolled a
      line every 300 ms: 40 of 40 handled, tiles sent 16 125 → 2 946; scrolling fast, exact
      7 ms after the last change instead of 150 (docs/benchmark.md). Headless sway only.
      (Off by default for a day, 45f1b21: scrolling a terminal had stopped working on the
      live desktop; not this, it turned out, but the client's wheel going to where the
      pointer last was, d02f288.)
- [ ] ~~4:4:4 chroma~~: not possible on the RX 9060 XT: its encoder has only 4:2:0 profiles
      (HEVC Main/Main10, AV1 Profile 0; docs/benchmark.md). Lossless tiles (above) instead.
- [ ] Mixed coding, as RDP's graphics pipeline does: text and UI regions lossless, moving
      regions as video, chosen per region from damage history.
- [x] Screen-content coding: AV1 measured against HEVC on terminal clips: through Mesa's
      VAAPI on the RX 9060 XT it is ~5 dB worse at equal size and encodes at half the speed
      (no palette or intra block copy exposed), so HEVC stays; `--codec av1` exists
      (docs/benchmark.md).

## Phase 6: hostile networks

- [x] A quality floor for the bitrate: VBR never spends bits past `--qp` (24), so a still
      screen's keyframes stop growing on a fast link (wallpaper 2.07 → 1.14 MB, text 0.60 →
      0.46 MB); the client may cap the bitrate (the Mac's data saver on a metered network:
      4 Mbit/s). QVBR measured worse (docs/benchmark.md).
- [x] Congestion control under QUIC that random loss doesn't stop: BBR (quinn's), the
      default since 2026-12-03 (GLIDECAST_CC=cubic for Cubic). A scrolling terminal at 100 ms
      and 5% loss: 7.3 → 30.9 frames a second, the longest wait 6.9 → 0.3 s; typing's p99 at
      30 ms and 5% 75 → 41 ms; a clean 5 ms path's typing p50 8.2 → 8.3 ms (noise). A higher
      bitrate now restarts the encoder only at twice the current one (each restart is a
      keyframe; BBR's window climbs in steps). Not tried on a real lossy link (docs/benchmark.md).
- [ ] Delay-based rate control (GCC-style) for the video itself. Today: pacing (crates/server/
      src/pace.rs) that cuts to what the path carried when the round trip shows a queue (25 ms
      and half the path's own over it), cuts for a loss only with such a queue, and grows only
      while its rate is used; the encoder's bitrate follows it when the screen is still (a
      VAAPI encoder restarts with a keyframe to change it); capture held back while the link
      drains. A 5 Mbit/s link (netem) and a flood of text: capture to received p50 ~100 → 70 ms,
      p95 250–880 → 157–171 ms, the same ~12.3 frames a second (docs/benchmark.md). The old
      pacer's ~2.7 of 5 Mbit/s came from loss reports that weren't congestion (GSO batches
      arriving 20 ms apart read as a frame's tail lost). Not tried on a real weak link.
- [ ] The bitrate following the link during motion. Measured live (docs/benchmark.md,
      2026-12-03, later): on content that changes everywhere VBR is already at QP 51 (2 or
      10 Mbit/s asked make what CQP 51 makes), so a per-frame QP offset can't cut anything and
      the trim that drove one is removed. What cuts the bits there is fewer frames or fewer
      pixels (the ladder). Open: VBR's budget per frame assumes the configured 60 fps, so at the
      ladder's 15 a frame gets less than the link allows; telling it the real frame rate means
      a new encoder.
- [ ] ECN / L4S: the network marks congestion before queues build (quinn and Apple support it).
- [x] Loss repair by RTT, as WebRTC does (feature bit 2048; docs/protocol.md, "Loss
      repair"): the client asks for missing fragments and frames (NACK datagrams), the server
      sends them again from the last second it keeps, ahead of everything waiting, and repeats a
      burst's last datagram 30 ms after it so that a frame lost whole is noticed; while QUIC
      sees loss, parity (one XOR datagram per 10, 5 or 3 fragments, by the loss) on every frame
      when the round trip is 20 ms or more, and on single-datagram frames (typing's echo) at
      any. scripts/bench-loss.sh (netem in a namespace of its own, 10/30/100 ms, 1 and 5%):
      typing's p99 240–609 ms → 23–126 ms, no keyframe after a loss; a scrolling terminal
      from 1–27 frames a second of keyframes to 30 (docs/benchmark.md). Not fixed: 100 ms with
      5% loss still stalls (QUIC's loss-based congestion window, see delay-based control);
      not tried on a real lossy link yet.
- [ ] Long-term reference frames: after a loss, the next frame builds on one the client
      acknowledged, instead of a keyframe (Zoom, NVIDIA's reference-frame invalidation).
      Not through ffmpeg's `hevc_vaapi`: it picks every reference itself (the previous
      frame) and has no option or side data to name another. The GPU and driver can
      (docs/benchmark.md, 2026-12-02): Mesa 26.3's VAAPI takes the application's DPB (the
      `reference_frames` it lists stay, long-term flag included) and its one L0 reference
      from the slice's `ref_pic_list0`, so it needs our own libva encoder (below).
- [ ] Temporal layers (SVC): frames can be dropped under pressure without breaking the ones
      after them.
- [ ] State, not a stream (mosh's SSP): after a loss, send the newest picture, never a stale one. Done
      for a link that falls behind: capture skips to the newest picture (logged).
- [x] Degrade in order on a weak link (crates/server/src/degrade.rs): when capture is held
      back by the pacer's backlog for over a quarter of a second in two windows in a row, a
      step down: the overview at 2 fps, then off; the main stream at most 60, 30, 15 fps
      (the one way to cut the video's bitrate at once: VAAPI's VBR budget is per frame, and a
      new bitrate is a new encoder and a keyframe); then 3/4 and 1/2 resolution (a keyframe
      each, so only after four windows behind, and back up only after 15 s). Up a step after
      3 s without falling behind, twice as long after an undone step up. A 5 Mbit/s link
      (netem) and a terminal flooding random text, whole view: 7.0 → 10.4 frames a second, capture to
      received p50 286 → 60 ms, p95 466 → 250 ms; a viewport with the overview: p95 227 → 103
      ms, the overview going first (docs/benchmark.md). Not tried on a real link.
- [x] The desk monitor powered off by an idle daemon (swayidle → `niri msg action
      power-off-monitors`): niri stops sending windows frame callbacks, so they stop drawing
      and the capture freezes (copies still complete; nothing changes). The server reads the
      connector's DPMS state from sysfs and the client says "the desktop's display is off"
      instead of freezing silently; niri powers on at any input, glidecast's virtual
      keyboard and pointer included (and that input resets the idle timer, so it doesn't go
      off while used remotely); `--wake-display` powers it on as soon as it goes off while a
      client is connected. Not observed on the live desktop yet (sysfs and niri's code
      read; the server side unit-tested). Long term: a headless virtual output of its own.
- [x] Survive Wi-Fi changes and sleep: QUIC keep-alive and migration (a fresh socket on
      waking), and when the connection dies the client keeps its picture, dimmed, and
      reconnects with backoff forever; the server hands a reconnecting client its warm
      pipeline. Not yet tried across a real Wi-Fi change or lid close.

## Phase 7: prediction

Show on the client what will very likely happen, then correct it when the real picture
arrives; away from home, this is what makes it feel local.

- [x] Typing: draw the typed character at the cursor at once (mosh's local echo), for
      terminals that are at a prompt or in an editor
      ([docs/prediction.md](docs/prediction.md)): the cursor and cell size learned from the
      echoes' damage, armed after two confirmed echoes. Headless foot: 38 of 40 letters
      guessed, all confirmed, none wrong; drawn the moment the key goes. Still to do: the
      terminal's own glyphs and colours (from the lossless tiles; the client needs a CPU
      copy of them first), and a measurement over a long path.
- [ ] Scrolling: move the picture already there at once; fill in the revealed lines as they
      arrive.
- [x] Dragging niri's strip: a sideways swipe, fitted, drags niri's view as its Mod +
      middle-button drag does (the server holds Mod and the button and moves the pointer), and
      every frame of the drag says how much of it its picture shows; the client draws the
      picture shifted by the rest, so it follows the fingers at once and niri's frames take
      over (docs/protocol.md, Strip drags). Nested niri, 600 points in 400 ms: the picture
      moves here 8 ms after the swipe starts at any round trip, niri's own picture 75 / 101 /
      159 ms at +0 / 30 / 100 ms. niri moves exactly by what is sent (scripts/test-strip.sh).
      Each frame's tag is measured on the picture (crates/server/src/shift.rs: rows of the
      frame matched against the frame before's, shifted; the timing's guess only where no
      clear shift is found): `MOVE=1 scripts/test-strip.sh`, every tagged frame of three
      drags checked against a screenshot, 100% exact while dragging at 1000 and 3000 px/s
      (the timing's guess: 16 and 48 px off). Not yet: what the drag reveals is black until
      niri's picture comes (the picture cache has nothing of the columns off screen), and the
      live desktop (Mod comes from the uinput keyboard; never tried there).
- [ ] niri's other actions (focus a column, switch workspace, move a window): played locally
      from the cache and niri's geometry, the real frames replacing them. niri 26.04's IPC
      gives no tile positions for tiled windows (newer niri does, for those in view).

## Phase 8: window-manager native

- [ ] Viewport follows focus.
- [ ] ~~Per-window streams~~: dropped by the user's choice (2026-12-03). Single niri windows
      in Mac windows of their own (niri's window screencast over PipeWire, feature bits 512 and
      1024, c1f2551 and a2e8003) were built and then removed; the bits and message types are
      retired.
- [x] Background motion at a lower frame rate: with no input for a second and under a
      twentieth of the view changing (a spinner, a clock, a progress bar), at most 30 fps
      (GLIDECAST_QUIET_FPS); input brings the full rate back at once. A clock redrawn every
      5 ms: 31 → 21 frames a second, 0.20 → 0.13 Mbit/s.
- [x] More quality in the focused window (the user's choice: not the pointer's area): a region
      of interest GLIDECAST_FOCUS_QP (6) QP better than the rest. Mesa honours regions under
      VBR (offline, 2 Mbit/s: 37.2 → 42.9 dB inside, the rest 37.6 → 38.2). Where the window
      is: niri's focus ring on the captured picture, found with the tile's size from IPC and
      the ring's colours from niri's own config (active-color or active-gradient, read again
      when it changes; crates/server/src/focus.rs). scripts/test-focus.sh with the user's ring
      (a gradient from the accent blue into violet, rounded corners, shadow, translucent
      blurred terminals): 27 of 27 exact, floating windows included (IPC's floating place was
      right: the nested niri's picture is upside down in its buffers); an orange ring 9 of 9
      (the old bluish rule: 4 of 9 and 0 of 9). Not measured on the live desktop: the quality
      gained there, the lookups' cost.
- [ ] Warm a workspace's stream on hover.

## Phase 9: beyond niri, beyond GPUs

- [ ] Software encode (x264 zerolatency / OpenH264) and a lossless tile mode for weak hosts.
- [ ] Adapters: sway/i3, Hyprland, KDE (KWin over D-Bus), GNOME (Shell extension).
- [ ] Input through libei (GNOME, KDE).
- [ ] Headless virtual outputs.

## The Mac client

- [x] System shortcuts to the desktop (⌘Tab, ⌘Space, ⌘\`, ⌃→, …): an event tap, only while
      the viewer is focused, toggled with ⌃⌥K, on by default with the Accessibility
      permission; a `keys` file renames modifiers (cmd ↔ ctrl). The tap itself is tested by
      hand only (a test can't focus a window on the user's Mac); the mapping is unit-tested.

- [x] Shortcuts sent as others from the keys file (`cmd+v = shift+Insert`): niri runs key
      bindings only for real keyboards (smithay's virtual keyboard goes straight to the
      focused window), so ⌘V as Super+V never reached a niri Mod+V binding (pasting through
      wtype) and nothing was pasted. scripts/test-paste.sh (nested niri, the real client).
- [x] niri's key bindings through glidecast (Mod+Enter, Mod+1, Mod+V, …): the server types
      on a uinput keyboard of its own (a real keyboard to niri) whatever the desktop's layout
      has, and only what it lacks (accents on us) on the Wayland virtual keyboard; only when
      it captures a physical output (never for a headless or nested test compositor),
      falling back to the virtual keyboard without /dev/uinput (the log says which).
      Tested: the keysym → evdev mapping (unit), and the device in a throwaway Linux VM
      (scripts/test-uinput.sh: Shift+A typed, read back from the kernel). Not tested on the
      desktop (a uinput key there goes into the live session): by hand.
- [x] Glidecast.app: the Nix package builds `$out/Applications/Glidecast.app` (bundle id
      `com.unbalancedparentheses.glidecast`, an icon from `nix/app/icon.svg`, in the Dock,
      signed ad hoc); with no arguments it connects to the server of last time
      (`last_server`), and the first time to the one found, or one picked from a list on the
      screen; errors in an alert. Native full screen (⌃⌥↩, the menu, the green button).
      Permissions (Accessibility for the event tap) are tied to the signature: a stable one
      is the installer's (the README's `codesign` with a certificate of your own). Not tried
      on the user's screen by an agent (it would take the focus): by hand.
- [ ] Launch at login from the app itself (SMAppService), not only from the installer.
- [x] The desktop's notifications on the Mac (feature bit 256): the server watches the
      session bus (BecomeMonitor, beside the desktop's own daemon) for Notify calls, skips
      its own, coalesces bursts (3 at once, then one every 3 s, the newest saying "+N
      more"), keeps those of a reconnect's gap, and names the niri window of the sender (its
      process or an ancestor's window; inside tmux, the window of a tmux client on the pane's
      session). The Mac shows them (UNUserNotificationCenter in Glidecast.app, osascript
      unbundled) unless the viewer is the focused window; a click brings the viewer and
      focuses that window. scripts/test-notify.sh (its own session bus, nested niri, mako,
      tmux): 9 checks. The Mac side by hand (`glidecast --notify-test`; a click).
- [ ] Notification actions (buttons) both ways, and closing one on the desktop closing it
      on the Mac.

## Text input

- [x] Characters as the Mac's layout types them: dead keys (´ a = á), a layout's own letters
      (ñ ¿ ¡), right ⌥'s characters; left ⌥ stays Alt. The server gives any keysym its
      keymap lacks a key of its own (a new keymap for the virtual keyboard, keys held kept):
      Spanish typed into a us keymap. Unit-tested both sides; scripts/test-input.sh test 6
      types Spanish into a headless sway (to run). Layout sync needs no more than this for
      text: the Mac's layout decides the characters, the desktop's doesn't matter;
      shortcuts with Ctrl/Super take the Mac key's plain character.
- [ ] An IME (Japanese, Chinese) through winit's IME events.

## Finding and pairing

- [x] Pairing with a PIN (`glidecast-server pair`, `glidecast --pair HOST`): SPAKE2 over the
      PIN, bound to the TLS session; paired clients in `authorized_clients.paired` (works
      with Home Manager's read-only list). Tested over loopback QUIC (right and wrong PIN).
- [x] Discovery: `glidecast` alone lists the tailnet's peers that answer a QUIC handshake on
      7420, and the servers remembered; pick one.
- [ ] mDNS (`_glidecast._udp`) for a LAN without Tailscale.
- [x] Wake-on-LAN: the server reports its Ethernet address in Welcome; `glidecast --wake
      HOST`, and automatically when a remembered server doesn't answer (then retries for 2
      min). A broadcast works only on the same LAN; from elsewhere GLIDECAST_WAKE_CMD runs a
      command on a device that stays on there (ssh to it, `wakeonlan`). Not tried on the
      real desktop (its NIC's WoL setting is the NixOS config's: `networking.interfaces.<if>.wakeOnLan.enable`).

## Phase 10: public release

- [ ] Protocol spec (`docs/protocol.md`), packaging (Nix, Homebrew), docs, demo.

## The clipboard

- [x] Text and PNG images both ways over the connection (wlr-data-control on the server,
      NSPasteboard on the Mac), only while connected or reconnecting, never echoed;
      `scripts/test-clipboard.sh` against a headless sway.
- [ ] Linux and Windows clients; ext-data-control-v1 for compositors without the wlr one.

## Not now

Audio (maybe after phase 6), Windows or macOS hosts, browser clients, multi-user sessions.
