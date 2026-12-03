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
- [ ] Delay-based rate control (GCC-style); and delay-based congestion control under QUIC
      too (BBR): at 5% random loss and 100 ms, Cubic's window carries ~0.5 Mbit/s and video
      waits for it whatever is repaired (docs/benchmark.md, loss repair). Today: pacing towards QUIC's own estimate of
      the path (window / RTT), cut on loss or a growing round trip; the encoder's bitrate
      follows it (60%, from --bitrate up to 100 Mbit/s, changed when the screen is still,
      since a VAAPI encoder restarts with a keyframe to change it); capture held back while
      the link drains.
- [ ] ECN / L4S: the network marks congestion before queues build (quinn and Apple support it).
- [x] Loss repair by RTT, as WebRTC does (feature bit 1024; docs/protocol.md, "Loss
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
      159 ms at +0 / 30 / 100 ms. niri moves exactly by what is sent (scripts/test-strip.sh);
      whether each frame's tag is exact depends on the compositor's presentation times, off by
      30–100 px in the nested niri (not vblank times there), not measured on a real output.
      Not yet: what the drag reveals is black until niri's picture comes (the picture cache
      has nothing of the columns off screen), and the live desktop (Mod comes from the uinput
      keyboard; never tried there).
- [ ] niri's other actions (focus a column, switch workspace, move a window): played locally
      from the cache and niri's geometry, the real frames replacing them. niri 26.04's IPC
      gives no tile positions for tiled windows (newer niri does, for those in view).

## Phase 8: window-manager native

- [ ] Viewport follows focus.
- [ ] Per-window streams, including windows scrolled off-screen; pin a remote window as its
      own client window.
- [x] Background motion at a lower frame rate: with no input for a second and under a
      twentieth of the view changing (a spinner, a clock, a progress bar), at most 30 fps
      (GLIDECAST_QUIET_FPS); input brings the full rate back at once. A clock redrawn every
      5 ms: 31 → 21 frames a second, 0.20 → 0.13 Mbit/s.
- [ ] Attention-aware bitrate: focused window and cursor area first (ROI: ffmpeg's VAAPI
      encoders take regions of interest as frame side data, and the RX 9060 XT reports 32
      ROI regions; whether Mesa honours them with VBR is not measured yet. Not started).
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

## Single windows as Mac windows

A niri window in a Mac window of its own (several at once, the whole-desktop viewer
optional), focus following the Mac window, a resize resizing it. docs/protocol.md, "Single
windows" (feature bit 512).

- [x] Capture: niri's window screencast. Cropping the output's capture works only while the
      window is on screen, and niri's IPC gives no on-screen position for tiled windows
      (26.04 fills `tile_pos_in_workspace_view` for floating windows only). niri implements
      `org.gnome.Mutter.ScreenCast` on the session bus: the server calls `CreateSession`,
      `RecordWindow {window-id}`, `Start` itself (no portal, no dialog) and takes the
      PipeWire node it names with a PipeWire stream of its own (crates/server/src/cast.rs):
      niri's dmabufs, linear XRGB8888 (offered as the only modifier; niri fixates it), into
      the VAAPI encoder as the output's captures go. Measured on the live session
      (`glidecast-server window-probe ID`, scripts/test-window-live.sh; RX 9060 XT, niri
      26.04, PipeWire 1.6): the first frame 4–5 ms after the cast starts, for windows on the
      active workspace and on five others; the window's size plus what niri draws around it
      (foot 1257 × 1368 comes as 1267 × 1378, Brave 2534 × 1369 as 2566 × 1410–1416, the
      height moving with its popups); afterwards frames only when the window changes. A nested
      niri can't cast at all (26.04 casts only into dmabufs, and its winit backend has no GBM
      device), so window streams are tested against the live session only, read-only: a
      view-only server on 7421, the probe and the client (`GLIDECAST_TEST_SECS`, windows drawn
      in the background) on the Mac, every cast checked stopped (`niri msg casts`).
- [x] Off-screen windows: niri renders the casts of every window on the output, whatever its
      workspace or place on the strip, but 26.04 sends frame callbacks to windows it doesn't
      show only every 995 ms. Measured: a terminal animating (an agent's spinner) cast at
      1.0 frame/s, gaps 1000 ms, on the active workspace and off it alike, because all of
      them were hidden then (the session was locked). So a hidden window that repaints
      continuously shows once a second; it is full rate once niri shows it (focusing its Mac
      window focuses it, which shows it). Not measured: the rate of a window on screen,
      unlocked (by niri's code, every refresh it changes, up to 144 Hz here). niri's main
      branch keeps frame callbacks going for cast windows (`is_window_cast_target`) and adds
      ext-image-copy-capture with ext-foreign-toplevel sources: single windows over Wayland,
      with damage, no PipeWire. A capturer for that was written and set aside (26.04 lacks
      both); worth taking up once niri releases them.
- [x] Streams: one per window, from 2, an encoder and a thread each (crates/server/src/
      windows.rs), at most 8; `WindowOpen`, `WindowClose`, `WindowStream` (opened, or ended
      and why), a `StreamStart` per size; the cast always stopped when the stream ends. Tried
      live: two windows at once, closed by the client mid-session, the server restarted under
      the client (it opens its windows again on the new session). Not tried (it would change
      the live desktop, and a nested niri can't cast): a window closing, moving workspace or
      output. By the code, a closed window ends the cast (niri closes the session and the
      PipeWire node goes) and its Mac window closes; one moving stays cast (niri casts every
      window of the output it is on).
- [x] The main picture optional: a 0 × 0 viewport pauses it (`glidecast --window` alone).
- [x] Client: a right click on a window in the bar, or `glidecast --window "title, app id or
      niri id"` (repeatable; `--desktop` for the whole desktop too), opens a Mac window per
      stream at one desktop pixel per point (smaller if it doesn't fit the screen)
      (crates/client/src/views.rs). Its own decoder per stream; lossless tiles and typing
      prediction only in the desktop's window for now (window frames carry no damage: niri's
      cast says nothing of what changed).
- [x] Focus: a Mac window focused asks niri `FocusWindow`, so keys go to it (they go to
      niri's focused window as from the desktop's window). Not tried live (it would move the
      live desktop's focus).
- [x] Pointer, tiled windows too (feature bit 1024; crates/server/src/place.rs). A centred
      column's place can't be worked out from IPC (a bar's exclusive zone shifts it: here
      48 px at the top, so tiles start at 60, not the 36 an even split gives), so the server
      measures it: the cast has `cursor-mode` metadata, each buffer saying where the pointer
      is in the window's picture; the server put the pointer, so the picture starts at the
      difference. The client sends points of the picture (`WindowPointer`, only from the
      focused Mac window, so niri's focus-follows-mouse doesn't take the keys elsewhere);
      the server moves by what the metadata says until it says the pointer is on the point,
      before every press and scroll (unless the last buffer already says so), and hovers go
      straight there while the place is sure (no niri event that may move windows since).
      Not found on screen, a click first has niri focus the window (bringing it on) and is
      checked again a buffer later, as niri slides it. Tested: the search (unit tests with a
      simulated niri: a tiled window under a 48 px bar, a stale buffer, a window scrolled
      since, off screen and sliding on, another workspace, a point off the output); and
      end to end on a nested niri (scripts/test-window-pointer.sh: the probe clicks four
      points of a floating wev on a workspace not shown; the server brings it on and every
      press lands on its point, wev says) with made-up metadata (`GLIDECAST_TEST_CURSOR=niri`:
      a nested niri can't cast), which also showed that niri maps the virtual pointer through
      the output's transform (the nested output is Flipped180; now undone). On the live
      session, read-only (`window-probe`): niri 26.04 with PipeWire 1.6 takes the metadata
      param and the first buffer of a cast carries the cursor. Not tried live (it would move
      the live pointer): a click or hover in a tiled window's Mac window, the sweep when the
      place isn't known, the slide after focusing.
- [x] Size, width only: the Mac window resized sets the niri window's width
      (`SetWindowWidth`, its own width: the Mac window's less the shadow margins) once the
      drag has stopped for 150 ms; a tiled window stays in its column; the Mac window then
      takes the height niri gives it. A floating window's height follows too
      (`SetWindowHeight`). Not tried live (it would resize a live window).
- [ ] The bitrate of window streams follows the link (they encode at `--bitrate`, the
      floor), lossless tiles per window (needs damage: niri's main branch's
      ext-image-copy-capture has it), the window's icon in the Mac window.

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
