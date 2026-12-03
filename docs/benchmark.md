# Measuring glidecast

## What is measured

- **Key to screen** (`scripts/bench.sh`): the client sends a key, and times it to the first
  new picture it puts on screen. That is input to photon minus the two displays' own latency
  (scan-out, panel), which a camera would add equally to both backends. The desktop side is a
  throwaway headless sway (1920×1080, foot running `cat`) on the real desktop's GPU, so the
  benchmark can type without touching the real session; the compositor, capture, encoders,
  network and client are the real ones.
  - *typing*: `x`, then BackSpace, by turns: one character changes.
  - *scrolling*: `FILL=1 KEYS=ff0d`: the terminal is filled with text first, then each Enter
    scrolls the whole screen of it by a line, the worst case for a damage-rectangle protocol.
  - For video, each run also prints medians of where the time went: the server's part
    (capture to handed to QUIC, from the frame's header), and the client's (frame complete
    to decoded, decoded to presented). Those two don't depend on the network, so they
    compare across days when the path changes.
- **The server alone** (`scripts/bench-server.sh`): on the desktop, no window and no
  network: a headless sway at 144 Hz (as the real desktop), the server on loopback, and
  `glidecast-probe` typing into it (`GLIDECAST_PROBE_KEYS`), each key timed to the next
  encoded frame received. That is input injection, the compositor, capture, encode and
  sending: everything the server's changes move. `GAP` sets how long after an answer the
  next key goes (300 ms; 5 ms is someone typing or scrolling fast), `REV` builds an older
  server from GitHub to compare against.
- **Decode alone** (`glidecast --decode-bench FILE`): the frames of a run recorded with
  `GLIDECAST_RECORD=FILE`, decoded by each of the platform's decoders one every 700 ms
  (`GLIDECAST_GAP_MS`), as typing feeds them: no window, no network, the same frames for
  each decoder.
- **Key to glass** (macOS): the client presents its own drawables (wgpu still draws into
  them) with a handler that reports `presentedTime`, when the frame was put on the panel.
  The bench prints key to glass and presented to on screen (the Mac's compositor and the
  panel's refresh). Only the panel's own response time is left out. It needs the window
  visible: frames of an occluded window are never presented (time 0) and are left out.
- **Capture to screen** (the overlay, ⌃⌥S): for video, the compositor's presentation time of
  the captured frame (server clock) to the moment the client presents it (client clock),
  through a clock offset estimated from ping round trips (docs/protocol.md). It covers
  capture, encode, pacing, the network, decode, upload and draw; not input.
- **Glass to glass** needs a camera on both screens, which this setup doesn't have. The two
  above bracket it: key to screen is it minus the displays.

## The setup (2026-11-30)

- Desktop: NixOS, niri 26.04, 5120×1440 @ 144 Hz, Radeon RX 9060 XT (VCN, renderD128, the
  GPU niri renders on), glidecast-server encoding HEVC with VAAPI at 10 Mbit/s VBR.
- Client: MacBook Pro (Apple Silicon), VideoToolbox through ffmpeg.
- Network: Tailscale, a **direct WAN path** (the Mac was away from home, not on the LAN):
  7 ms RTT and ~18 Mbit/s desktop → Mac (iperf3, TCP) for the typing and scrolling runs; it
  degraded later to 0.6 Mbit/s with 10% loss (the passive runs).
- VNC: wayvnc 0.10 (ZRLE) and this client's VNC backend, over an ssh tunnel.

## Results

Key to screen, headless sway 1920×1080, 40 keys a run:

| | VNC p50 | VNC p95 | video p50 | video p95 |
|---|---|---|---|---|
| typing, run 1 | 15.5 ms | 19.0 ms | 23.1 ms | 25.8 ms |
| typing, run 2 | 16.9 ms | 55.8 ms | 21.3 ms | 91.3 ms |
| scrolling, run 1 | 522 ms (19 of 40 keys over 2 s) | 1411 ms | 23.3 ms | 29.1 ms |
| scrolling, run 2 | 379 ms (19 of 40 over 2 s) | 725 ms | 22.5 ms | 92.3 ms |

- Typing a character into a still screen, VNC is ~6 ms quicker: a few hundred bytes of ZRLE
  against video's encode (~3–4 ms) and, mostly, VideoToolbox's decode (~8 ms a frame, the
  same at 1080p as at 5120×1440: the decoder waking for sparse frames, not the pixels).
- Once the whole screen changes, VNC falls apart (hundreds of milliseconds to seconds; half
  the keys never answered within 2 s) while video stays at ~23 ms.
- Video's capture to screen in those runs: 10–15 ms (server capture ~1.5 ms, encode
  3–5 ms, network ~4 ms, decode ~8 ms).

Against the live niri session (5120×1440, view-only, whatever was on screen):

- On the 7 ms / 18 Mbit/s path: 25–35 ms capture to screen for ordinary updates; the first
  keyframe (~550 KB) took ~0.7 s paced at 10 Mbit/s.
- On the degraded path (0.6 Mbit/s, 10% loss): VNC showed nothing at all in 30 s (its first
  full update never completed); video's keyframes arrive (reliable streams) but take seconds,
  as anything of that size must at that rate.

## Not measured yet

The home LAN (where VNC was usable and the latency targets apply), a phone hotspot,
Moonlight + Sunshine, glass to glass with a camera. On a LAN the same benchmark is
`scripts/bench.sh` from the Mac at home.

## Cutting video's latency (2026-12-01)

ROADMAP phase 3½, one step at a time, each measured before and after. The network that day
was not the one above: the Mac was on a phone hotspot and Tailscale could not make a direct
path, so everything went through its São Paulo relay (DERP, over TCP): ~100 ms round trip
with jitter. Key to screen is mostly that round trip, so the steps are judged by the parts
that don't depend on it (the per-part medians and the decode benchmark), with key to screen
alongside. The Mac (M5 Max, macOS 26.6) was also busy with other work (load average 7–11).

Baseline, typing, 40 keys: VNC p50 109.9 ms (p95 125.3); video p50 113.3 ms (p95 133.5),
of which server 2.2 ms, client: arrived to decoded 4.1 ms, decoded to presented 1.3 ms.

### 1. VideoToolbox driven directly, IOSurface into Metal

Our own `VTDecompressionSession` (crates/client/src/vt.rs): real-time, synchronous decode
into IOSurface-backed NV12; the renderer makes each plane a Metal texture over the surface
(wgpu's Metal interop) and converts to RGB from there. No `av_hwframe_map`, no upload.
ffmpeg stays the decoder on Linux and Windows (and on the Mac with
`GLIDECAST_FFMPEG_DECODE=1`).

| | ffmpeg (VideoToolbox hwaccel, map + upload) | VideoToolbox direct |
|---|---|---|
| decode, typing pace (700 ms apart), p50 / p95 | 5.60 / 6.09 ms | **3.26 / 3.58 ms** |
| decode, back to back (16 ms apart), p50 / p95 | 3.35 / 3.70 ms | **1.37 / 1.57 ms** |
| decoded to presented (bench median) | 1.1–1.3 ms | **0.6 ms** |
| key to screen p50 (bench, ~100 ms relay) | 113.3 ms | 108.3 ms |

(`--decode-bench`, the 122 frames of a 30-key typing run at 1920×1080, the same frames for
both.) About 2.3 ms off decoding and 0.6 ms off the upload: ~3 ms per frame.

What stays: a frame after a pause decodes in ~3.3 ms against ~1.4 ms when the decoder is
busy. That is the hardware decoder waking up; the `RealTime` property does not change it
(3.29 vs 3.28 ms with and without, 300 ms apart). The earlier ~8 ms figure was ffmpeg's
path measured on the live 5120×1440 desktop, mapping included.

### 2. 120 Hz on ProMotion, every frame presented the moment it is decoded

Already so before this step: a decoded picture is drawn at once (a user event, not a
redraw request), into a layer with display sync off (wgpu's Immediate mode on Metal). What
is new: a `CADisplayLink` on the window's view asking for 120 Hz (`preferredFrameRateRange`
80–120, preferred 120) from the moment input goes out or a picture comes in until a second
after the last one, so the panel is at its fastest refresh when the answer arrives; it
reports 120 Hz while running. Nothing is drawn on its ticks. `GLIDECAST_PROMOTION=0` turns
it off, to compare.

The measurement that would show it, presented to on screen (from `presentedTime`), 20 keys
each, alternating (the path that hour: ~40 ms round trip):

| | link off | link on |
|---|---|---|
| presented to on screen, p50 | 5.7 ms, 10.7 ms | 6.1 ms, 9.1 ms |
| presented to on screen, p95 | 15.1 ms, 34.4 ms | 37.7 ms, 36.4 ms |

No difference: the Mac was in use the whole time (the window was occluded and shown again
during the runs), and with the user's own activity on screen the panel was already running
at 120 Hz. The link matters when nothing else on the Mac is moving and ProMotion has
dropped the refresh rate; that case needs the Mac left alone during a run and is not
measured yet. Kept because it costs nothing when idle and cannot add latency. One finding
from the new measurement: the Mac's own compositing (present to on screen) is 6–11 ms at
the median, as much as decode and capture together.

### 3. Capture timed to the compositor

What the server did: capture was already driven by the compositor, not a timer. While the
screen is still, a `copy_with_damage` request is outstanding and the compositor fills it
with its next damaged frame. But two things held a ready frame back: the frame rate cap
(`--fps`, 60) slept out the rest of 16.7 ms after every capture, and after every refinement
too; and the next copy was requested only after the frame was encoded and sent.

Now: the next copy is requested the moment a frame is ready, before it is encoded (a
request is always waiting); a refinement no longer starts the cap's interval; and the cap
is 120 fps, the client's refresh rate (it only limits; a still screen still sends nothing).
The encoder's rate-control buffer stays the size it was at 60 fps.

`scripts/bench-server.sh`, 1920×1080 at 144 Hz, 60 keys each:

| | before (0911bf7) | after |
|---|---|---|
| typing, a key 300 ms after the last answer, p50 / p95 | 3.41 / 4.37 ms | 3.41 / 4.20 ms |
| typing fast, 5 ms after the last answer, p50 / p95 | 8.93 / 9.79 ms | **3.40 / 4.09 ms** |
| scrolling fast (Enter in a full terminal), 5 ms apart, p50 / p95 | 9.96 / 12.87 ms | **4.12 / 4.83 ms** |
| typing fast, after, but `--fps 60` | | 8.94 / 9.84 ms |

The whole gain is the cap: with `--fps 60` the new loop measures the same as the old one,
so asking for the next copy early and the refinement fix are neutral here (kept: they take
out a wait that could happen, not one this benchmark hits). Typed slowly, nothing changes:
3.4 ms from key to encoded frame received, of which ~2.1 ms is capture to sent (encode,
mostly), the rest the key's injection and the compositor drawing it.

### 4. The encoder: low-latency settings, no big keyframes

What was already low latency: no B-frames, `async_depth=1` (a packet out for every frame in),
`LOW_DELAY`, encode on the GPU's video engine straight from the dmabuf. Measured on the
RX 9060 XT (VCN 5, Mesa radeonsi through ffmpeg's `hevc_vaapi`), with the server benchmark
(1920×1080, a terminal full of text) and view-only on the live 5120×1440 desktop:

| | keyframe | P-frame (typing) | encode |
|---|---|---|---|
| defaults, 1080p | 331 KB | ~600 B | 2.1 ms |
| `compression_level=1` (VA quality level), 1080p | 170 KB | ~380 B | 2.4–2.7 ms |
| `compression_level=7`, 1080p | 227 KB | ~420 B | 10.5 ms |
| defaults, 5120×1440 (live, view-only) | 479 KB | | 4.2–5.2 ms |
| `compression_level=1`, 5120×1440 | 479 KB | | 4.2–5.0 ms |
| `max_frame_size=40000`, 1080p | 316 KB | | 2.4 ms |
| `max_frame_size=15000`, 1080p | 197 KB | | 2.4 ms |
| rate-control buffer 160 kbit (`bufsize`), 1080p | 263 KB | | 2.2 ms |

- The driver's default preset is already its fastest; slower ones buy nothing that matters
  here (at 5120×1440, nothing at all). Unchanged.
- **Nothing caps a keyframe.** The driver advertises `VAConfigAttribMaxFrameSize`, but a
  40 KB limit still gave a 316 KB keyframe; a tight rate-control buffer is not held to
  either. A keyframe of the whole desktop is ~480 KB, ~0.4 s at 10 Mbit/s.
- **Intra refresh is not reachable through ffmpeg.** The GPU and Mesa support it
  (`vainfo -a`: `VAConfigAttribEncIntraRefresh` rolling row, rolling column, P-frame), which
  would refresh a band of the picture per frame instead of sending a keyframe, but ffmpeg's
  VAAPI encoders have no option for it (`ffmpeg -h encoder=hevc_vaapi`: no intra refresh), and
  its `VAAPIEncodeContext` has no hook to add the `VAEncMiscParameterTypeRIR` buffer. Getting
  it means our own libva encoder (writing the HEVC parameter sets and slice headers, and
  rate control, ourselves; what this server avoided by using ffmpeg) or a patched ffmpeg.
  Not done; ROADMAP keeps it.
- **Slices as they are produced: not possible here.** `hevc_vaapi` can cut a frame into
  slices, but VAAPI hands back the coded buffer only once the whole picture is encoded
  (`vaSyncSurface`, then the buffer is mapped), so there is nothing to send early. With the
  whole 1080p frame encoded in ~2 ms (5 ms at 5120×1440) the most slicing could save is about
  that, and the client's decoder would need the same. Not done.

What changed: **keyframes only when asked** (`--gop 0`, the new default; it was a keyframe
every 600 frames of activity, every 5 s at 120 fps). Keyframe requests travel on the
reliable control stream and keyframes on reliable streams, so the periodic ones were only
insurance, and each was a whole picture: a stall of hundreds of milliseconds on a
10 Mbit/s link, every few seconds of scrolling. 1500 keys of fast scrolling: 3 keyframes
before, 1 (the first) after. In the benchmark the extra ones were of a blank screen
(766 bytes), so the latency numbers don't move (p50 4.0 ms, max 14 ms either way); on a real
desktop each would be ~480 KB.

### 5. Input as datagrams, with redundancy

Input went on one reliable QUIC stream: a lost packet held every later key back until QUIC
resent it. Now (when both sides say so in `Hello`/`Welcome`) each batch of input goes as a
datagram carrying a sequence number and the last up to 16 events; the server applies each
event once, in order; the last datagram of a burst is sent again after 5, 20 and 60 ms
(docs/protocol.md).

To measure it without touching the network (or the desktop's system configuration),
`GLIDECAST_LOSS=P` makes the client's (or probe's) socket drop that share of the packets it
sends, at random; `scripts/bench-server.sh` passes it as `LOSS`, and `INPUT_STREAM=1` keeps
input on the stream. 100 keys each, loopback, sway at 144 Hz:

| key to encoded frame received | stream, no loss | datagrams, no loss | stream, 10% loss | datagrams, 10% loss |
|---|---|---|---|---|
| p50 | 3.48 ms | 3.60 ms | 3.47 ms | 3.49 ms |
| p95 | 8.46 ms | 4.39 ms | 30.71 ms | **9.96 ms** |
| max | 16.0 ms | 13.7 ms | 31.4 ms | 25.3 ms |

Without loss, the same. With one packet in ten lost, a key that lost its packet waited for
QUIC's retransmission on the stream (~28 ms here, on loopback; on a WAN the loss timer scales
with the round trip, so more), and ~5 ms (the first repeat) as a datagram; the worst case is
both the datagram and its first repeat lost (the 20 ms repeat). On a real path the gain is
larger than on loopback, and the same for pointer motion and clicks.

## Where this leaves typing (summary)

Per frame, typing at the 1080p headless desktop, before → after:

| | before | after |
|---|---|---|
| server: key to encoded frame (sparse / fast typing) | 3.4 / 8.9 ms | 3.4 / 3.4 ms |
| client: decode (typing pace) | 5.6 ms | 3.3 ms |
| client: decoded to presented | 1.1–1.3 ms | 0.6 ms |
| one lost input packet | a retransmission (≥ 1 RTT + ~25 ms) | ~5 ms |

On the 7 ms direct path of the first measurements (key to screen 22 ms with video), that is
~3 ms off every frame and ~5 ms more when typing fast: ~16–19 ms, level with VNC's 16 ms,
not yet the 10–12 ms aimed at. What remains, in order of size: the network round trip
(7 ms; 100 ms through a relay), the Mac's compositing (present to on screen, 6–11 ms, not
counted in key to screen), the decoder's wake-up after a pause (~2 ms of the 3.3), and the
encode (~2 ms at 1080p, ~4.5 ms at 5120×1440, until phase 4 encodes only the viewport).
These numbers were taken on a relayed path (40–110 ms round trips), so key to screen itself
could not show the gain; it should be measured again on the direct path or the home LAN.

At the end the path went direct again (Tailscale, ~45 ms round trip, still the phone
hotspot), and one before/after pair was run on it, 30 keys of typing each: before is the old
server (0911bf7) with the ffmpeg decoder and no display link, after is everything above.

| | VNC (before) | video before | video after |
|---|---|---|---|
| key to screen p50 / p95 | 51.0 / 59.2 ms | 58.8 / 66.6 ms | 56.3 / 112.1 ms |
| client: arrived to decoded, decoded to presented | | 5.9, 1.9 ms | **2.9, 0.7 ms** |
| presented to on screen p50 (samples) | 33.3 ms (6) | | 5.6 ms (5) |

The client's part fell from 7.8 to 3.6 ms; key to screen moved by about that (the p95 is one
network hiccup). Presented to on screen: 33 ms for the VNC run without the display link
against 5.6 ms with it hints at what the link is for, but with five or six samples each (the
window was mostly covered) that is a hint, not a measurement.

## niri through the server, and skipping a backlog (2026-12-01)

Bar clicks (focus a workspace, a window) went over ssh: `ssh desktop sh -c 'niri msg action
…'` through a ControlMaster, one remote command per click. Now they are a `NiriRequest`
on the QUIC connection, sent to niri's socket by the server (docs/protocol.md). Measured
from the Mac with a read-only request (`Version`: what a click costs before niri acts on
it), against a view-only server of my own on the live session, both at the same time and
under the same video load, ~36 ms round trip (Tailscale direct, phone hotspot):

| | ssh (`niri msg version` through the client's ssh mux) | through the server (`glidecast-probe`, `GLIDECAST_PROBE_NIRI`) |
|---|---|---|
| p50 | ~155 ms (140–290, 12 runs) | **46 ms** (36–60, 30 requests) |

Click to photon is that plus the same video path either way (niri switching, capture,
encode, network, decode: one frame), so ~110 ms less per click. (Measured alone, with the
link quiet, ssh took 150–170 ms; through the server, while a keyframe was on its way,
requests waited behind it: p50 120 ms, min 50.) niri's event stream comes the same way, on
a stream of its own, instead of a long-lived ssh.

While niri animates a switch, every frame changes the whole screen. When the link can't
keep up, the server holds capture back; before, the copy it then encoded was the one the
compositor had filled while it waited, the oldest picture. Now, held back by two frame
intervals or more, the server drops that copy and asks for the screen as it is (a copy
without damage, which also catches an animation that ended meanwhile), and logs it. Tested
at 3840×2160 with pacing capped at 1 Mbit/s: `the link is behind (725 ms held back):
skipping to the newest picture`.

## Reconnecting, and the first frame (2026-12-01)

A client and a server of my own (headless sway, port 7421; not the user's service), on an
8 ms path that evening: the server frozen (SIGSTOP) for 8 s, resumed, then killed and
started again 4 s later, while the client typed 60 keys. The client said `connection lost
(nothing from the server for 5 s); reconnecting` and `connected again` both times, carried
on typing, and lost the 5 keys sent while it was down (dropped on purpose, not replayed);
on the first reconnect the server reused the pipeline (`capturing HEADLESS-1 again, the
pipeline kept from 3 ms ago`).

First frame, a probe connecting to a still screen (from start to its first frame):

| | niri, 5120×1440 (live, view-only) | sway, 1920×1080 |
|---|---|---|
| before (0911bf7) | 71–109 ms | 16–36 ms |
| after, a new pipeline | 39 ms | 33 ms |
| after, the pipeline kept from the last client | **10–13 ms** | 7 ms |

(The screen in those runs wasn't perfectly still, so the old server's copy didn't wait long;
on a really still niri desktop it waited until something changed, seconds, which the
plain first copy fixes.)

Benchmark windows on the Mac (`--bench`) no longer take the keyboard: the app runs as an
accessory (no Dock icon, no menu bar), is never activated, and its window is transparent and
click-through (it still draws and presents, so the timings hold; `presentedTime` isn't
reported for it, so key to glass needs a normal window). Checked: the frontmost app was the
same before, during and after each run.

## 4:4:4 chroma: not on this GPU (2026-12-01)

4:2:0 halves the colour resolution both ways, which is what smears coloured text and
one-pixel coloured lines. 4:4:4 would need an encoder profile for it, and the desktop's
GPU has none: `vainfo` on the RX 9060 XT (Mesa 26.3.1, radeonsi, gfx1200) lists, for
encoding, `VAProfileHEVCMain`, `VAProfileHEVCMain10` and `VAProfileAV1Profile0`, all 4:2:0.
There is no `VAProfileHEVCMain444` (HEVC Range Extensions) and no AV1 Profile 1 (AV1's
4:4:4 profile); AMD's video encoders (VCN) don't encode 4:4:4 at all, so this is the
hardware, not a missing driver option, and ffmpeg's `hevc_vaapi` has nothing to select.
Whether VideoToolbox would decode it in hardware on the Mac doesn't matter while nothing
can encode it. What fixes text instead is phase 5: still regions resent losslessly (in full
colour) over the video. A software 4:4:4 encode (x265) of 5120×1440 would cost tens of
milliseconds a frame, far past this work's budget.

## Frame rate: the client's refresh (2026-12-01)

The client says its display's refresh rate in `Hello` (`NSScreen.maximumFramesPerSecond`:
120 on the MacBook Pro's ProMotion panel), and the server sends at most min(`--fps` (120),
that, the captured output's current refresh from `wl_output`) frames a second; it logs
the result (`capturing DP-1 (5120x1440) … up to 120 fps`).

Encode headroom at 5120×1440 on the RX 9060 XT, the server benchmark with the whole screen
scrolling (a key 5 ms after each answer, 300 keys): encode 5.4–5.5 ms a frame, key to
encoded frame received p50 8.5 ms (p95 9.9). At 120 fps a frame has 8.3 ms, so ~35% is
left; one frame at a time the encoder would top out near 180 fps. (Phase 4's viewport,
encoding only what the client shows at its size, would cut this further.)

## The bitrate follows the link (2026-12-01)

The encoder ran at `--bitrate` (10 Mbit/s) whatever the link, and the pacer drifted back to
its start whenever it wasn't backlogged: 10–12 Mbit/s even on a 5 ms path. Now the pacer
moves towards what QUIC's congestion control finds the path carries (its window over the
round trip; keyframes on reliable streams fill that window, so it is measured), a quarter at
most a second, up to `--max-rate` (100 Mbit/s); it is cut on loss (30%) and when the round
trip stays over twice the path's own plus 10 ms for two seconds (15%). The encoder aims at
60% of the pacing rate, never below `--bitrate`, unless the client set a bitrate. ffmpeg's
VAAPI encoder takes rate control only when opened, so a new bitrate means starting it again
with a keyframe: that happens only when the screen has gone still (in place of the
sharpening re-encode), and only for a change of more than a quarter. The overlay shows
"encoding at N Mbit/s" next to the pacing rate.

On the live desktop, view-only, a probe on the Mac asking for a keyframe every 5 s for 60 s
(Tailscale direct, ~5 ms):

| | before (bba141e) | after |
|---|---|---|
| encoder bitrate | 10 Mbit/s throughout | 10 → 14.6 → 22.9 → 35.8 → 44.7 → 55.9 Mbit/s in ~25 s |
| pacing rate | 10–12 Mbit/s | 10 → 100 Mbit/s |
| keyframe of the whole desktop (5120×1440) | ~1.4 MB | ~3.8 MB at 56 Mbit/s |
| keyframe capture to received | 56–80 ms, or 465–490 ms (half of them) | 50–80 ms at 1.4 MB, 120–150 ms at 3.8 MB; 240–670 ms while ramping |

"Sharpness" here is bits for the same picture: at 56 Mbit/s a keyframe of the same screen
carries 2.7× the data, and P-frames get the same headroom. The cost is the other column: a
bigger keyframe takes longer, ~125 ms instead of ~60 at this path's speed, and while the
bitrate climbs each step is a keyframe of its own. Measured as bits, not as pixels: a
pixel-exact comparison of the decoded picture with the captured one comes with phase 5's
lossless tiles, which need that readback anyway.

## Phase 4: the viewport (2026-12-01)

The client sends what it shows (desktop region, device pixels); the server crops and scales
on the GPU before encoding (docs/protocol.md). Server benchmark at 5120×1440, the terminal
printing random text all the time (`CMD='… base64 /dev/urandom …'`, the worst case for
bits), keys 30 ms apart:

| | bitrate | encode | key to encoded frame received, p50 |
|---|---|---|---|
| whole desktop at 5120×1440 (before) | ~17 Mbit/s | 5.0 ms | 9.3 ms |
| fitted: the whole desktop at the Mac window's 3376×950 | **~7.8 Mbit/s** | 3.2 ms | **4.3 ms** |
| zoomed onto a 1920-wide window (sent at 1:1, 1920×1440) | ~17.5 Mbit/s | 2.9 ms | 7.0 ms |

Fitted, the picture is what the Mac can show, a bit over half the pixels: half the bits and
the encode. Zoomed onto a window, the encode is the window's pixels only; the bitrate stays
because here all the changing text was inside that window (a desktop where other windows
change too gains as much as they cost). With text that scrolls as plain motion the bitrates
are all small and the keyframe a size change costs dominates. Checked on the Mac client
(fitted, and zoomed onto a region): each picture lands in its place.

Click to photon for a bar click is niri's part (46 ms through the server, above) plus one
frame; the viewport shortens that frame by the encode saved (2–3 ms at 5120×1440).

## Phase 4: the overview stream (2026-12-01)

While the client shows part of the desktop, the server also sends the whole of it, small
and slow (stream 1: 1280×360 at 5120×1440, at most 10 fps, 1 Mbit/s VBR, its own VAAPI
encoder, from the same captures, after each main frame; docs/protocol.md). The client draws
it into the desktop texture and the viewport's last picture over it again.

Server benchmark at 5120×1440, the terminal printing random text all over the screen all the
time, the probe zoomed onto 1920×1440 of it (sent at 1:1), keys 30 ms apart; 3 s after the
viewport it asks for the whole desktop at 3376×950 (`ZOOMOUT=3,3376,950`):

| | main stream | overview | key to encoded frame, p50 / p95 | outside the viewport at the zoom-out |
|---|---|---|---|---|
| no overview (before) | 11.6 Mbit/s | — | 3.93 / 9.06 ms | as old as the zoom-in (3 s here; any age) |
| overview | 11.3 Mbit/s | **0.40 Mbit/s**, 8.7 fps while on, one 1280×360 keyframe | 4.05 / 8.78 ms | **55 ms old** |

The overview costs nothing measurable on the main stream's latency (it is encoded after the
main frame has gone) and ~0.4 Mbit/s with text changing everywhere (nothing when the screen
is still). Zooming out, the whole desktop's own picture still needs the encoder restarted at
the new size, a keyframe (548 KB here): 25 ms on loopback, but ~220 ms at 20 Mbit/s;
meanwhile the client now shows the desktop as it was ≤~100 ms ago instead of as it was
when it zoomed in. Checked on the Mac client (zoomed, `GLIDECAST_BENCH_VIEW`): both streams
decode and draw; typing p50 16.3 ms key to screen over the WAN path, as before.

## Input that goes wrong (2026-12-01)

Seen on the live desktop: typing stopped working, and before that a command was entered a
dozen times, as if Enter were held and niri repeating it; and a session ended with "capture:
Io error: Resource temporarily unavailable". The cause of both: a Wayland socket is
non-blocking, and when the compositor is slow to read for a moment, a flush returns EAGAIN.
Capture took that as fatal (the session ended); the input thread stopped on it, with key
releases still unsent, so niri kept the key down and repeated it, and nothing typed reached
it after that. Now EAGAIN is waited out (`wl.rs`) in capture and input, input reads what the
compositor sends it (it never did), and held keys are let go when the client goes silent.

`scripts/test-input.sh` (headless sway, the server on loopback):

| | 807bdde | now |
|---|---|---|
| 20 lines typed as datagrams, 10% of the client's packets lost | exact | exact |
| a client dies holding `x` (no release, no close) | **243 repeats** (until QUIC's 10 s idle timeout) | **19** (let go after 1.2 s of silence) |
| the same, and a new client connects at once | 1 | 1 |

The EAGAIN itself needs the compositor to stall; it isn't reproduced here, the code path is
plain. The client now also repeats its last input datagram up to a second later (was 60 ms),
so a Wi-Fi blip can't eat a key release either.

## Phase 5: lossless tiles (2026-12-01)

Where the desktop has been still for 150 ms, the server sends its exact pixels (64×64 tiles,
palette or raw, one zstd stream with a 16 MiB window; docs/protocol.md) and the client draws
them over the video. With tiles on, the server sends no refinements. Measured with
`scripts/bench-server.sh` (headless sway at 5120×1440, `VIEW=0,0,5120,1440,3456,972`: fitted
at the Mac's size; loopback) and `scripts/bench.sh DUMP=1` (the real client on the Mac,
1920×1080 over Tailscale).

| Terminal workload (5120×1440, fitted) | video only | video + tiles: video | tiles |
|---|---|---|---|
| typing, 40 keys 300 ms apart, a screen of text | 1.35 Mbit/s, 7 keyframes | 0.64 Mbit/s, 2 keyframes | 0.04 Mbit/s (2560 tiles, 10.5 MB raw → 80 kB, 133×) |
| output in bursts (40 lines a second, 20 s) | 0.52 Mbit/s | 0.13 Mbit/s | 0.06 Mbit/s (36 800 tiles, 150 MB raw → 160 kB, 932×) |
| idle, 20 s (both: the first keyframes) | 0.50 Mbit/s | 0.50 Mbit/s | 0.03 Mbit/s |

- **Pixel-exact.** The client's desktop texture (read back with `GLIDECAST_DUMP`) against a
  screenshot of the test desktop: 238 of 510 64×64 tiles exact with video only (the blank
  ones), **510 of 510** with tiles, and still 510 of 510 with 5% of packets dropped (lost
  frames forget the tiles until the keyframe; the server sends them all again after it).
- **Still to exact: 156 ms** from the last change (the last frame with damage arriving) to
  the tiles: the 150 ms of stillness and ~6 ms to read, encode and send a whole 5120×1440
  screen (1840 tiles: gbm_bo_map of the rows wanted 8.5 ms on the video thread, palette +
  zstd 5.6 ms on the tiles thread). It was 209 ms at first: the capture loop's poll slept a
  fixed 100 ms past its deadline (which also made refinements and the overview late), and a
  pass took at most 640 tiles every 100 ms; now the poll stops at the deadline and a pass
  takes the whole screen, at most every 50 ms.
- **Bytes.** Terminal text is a handful of colours: tiles are a palette (1 byte a pixel), and
  the long window makes a screen of text that scrolled by a line cost ~1 kB, since its rows
  were all seen before. Tiles are 5–30% of the video's bits on these workloads, and take the
  refinements' place (the video's bits halve to quarter).
- **Latency unchanged**: key to screen p50 14.8 → 14.2 ms (bench.sh, 40 keys), key to frame
  4.40 → 4.55 ms (bench-server, within noise).
- The video's own bitrate no longer climbs with the link while tiles are on (it changed only
  at refinements); the bitrate policy is the next step.

## AV1 against HEVC (2026-12-01)

The RX 9060 XT encodes AV1 (Profile 0) through Mesa's VAAPI, and the M5 Max decodes it.
Offline first: lossless clips of terminal workloads recorded from a headless sway at
1920×1080 (wf-recorder, FFV1), each encoded with `hevc_vaapi` and `av1_vaapi` as the server
does (no B-frames, one keyframe, async depth 1), a sweep of constant QP, and the server's VBR
at 10 Mbit/s; PSNR in RGB against the source, encode speed from ffmpeg's wall clock.

| Scrolling output, 446 frames | size | PSNR (RGB) | keyframe | encode |
|---|---|---|---|---|
| HEVC QP 24 | 206 kB | 50.1 dB | 190 kB | ~590 fps |
| HEVC QP 28 | 172 kB | 46.1 dB | 158 kB | |
| AV1 q 70 | 228 kB | 47.1 dB | 197 kB | ~300 fps |
| AV1 q 100 | 197 kB | 44.4 dB | 171 kB | |
| HEVC VBR 10 Mbit/s | 230 kB | 52.5 dB | 190 kB | |
| AV1 VBR 10 Mbit/s | 319 kB | 51.6 dB | 130 kB | |

At equal size HEVC is ~5 dB better on text, and encodes twice as fast; on the typing clip
AV1 was worse still (31 dB average against HEVC's 48, the same at every quality setting: it
doesn't converge on a still screen of text), and its smaller VBR keyframe is a blurrier one.
End to end (`SERVER_ARGS="--codec av1" scripts/bench.sh`, the client decoding through
ffmpeg's VideoToolbox hwaccel): server capture to sent 1.9 → 3.7 ms, key to screen p50
14.9 → 17.3 ms; decode the same (1.9–2.0 ms).

So HEVC stays the default. `--codec av1` exists for other hardware (the server takes the
codec asked for if the client decodes it, else HEVC, else H.264); the Mac decodes it through
ffmpeg, not vt.rs. No padding quirk showed at 1920×1080 (the decoded size was exact).

## Input that went wrong, again (2026-12-01)

On the live desktop, after an hour with reconnects, a loss episode and round-trip spikes:
"only the first key works", and other things stopped working. Two bugs in the client's
input path, both from the input datagrams (070f2f0), both worse under a busy network thread:

- Everything queued went into one datagram, which carries only the newest 16 events: in a
  burst of more than 16 (a key among pointer motions at 120 Hz, queued while the network
  thread was held up), the oldest were never sent, key presses and releases included.
- Control messages queued behind input (a new viewport while the pointer moved, a request
  to niri from the bar) were packed into the input datagram, which the server ignores for
  anything but input: the server kept streaming an old viewport for the rest of the session
  (keys reached the desktop but the part on screen never changed: they looked lost), and
  niri requests went unanswered. A restart fixed it because a new session sends the
  viewport again.

Fixed: a datagram goes out after every 16 events (`InputSender::push` says when), control
messages go on the control stream in any case, and the server takes a viewport it finds in
an input datagram (for 412289d clients). Also: a client replaced by another with the same
identity ("another client connected") stops instead of reconnecting (two windows used to
take the connection from each other every second), and the input repeat timer moves on
even when a datagram can't be sent. `scripts/test-input.sh` gained bursts (each line's
keys among pointer motions, all at once, pauses between lines: failed before, exact now)
and six sessions in a row; `scripts/test-client-input.sh` drives the real client (as
`--bench`, against a headless sway) through a server restart and a second client.

### Keys at the very start of a session (2026-12-02)

`scripts/test-input.sh` test 4 (bursts) lost its whole first line now and then: 3 runs of
4, with this server and with 854f918's alike; never test 1 (an event per datagram, 2 ms
apart). The probe sends the click and the first line in one burst the moment the first
picture arrives, the start of a session. Waiting before that burst fixed it (5 runs of 5, with a
500 ms pause or with only a timer tick of ~1 ms), and so did the server waiting, after
making its virtual pointer and keyboard and uploading the keymap, for the compositor to have
done so (a Wayland roundtrip) before injecting anything: 4 of 4, then the whole suite. The
real client hits the same moment after every reconnect. Which step sway dropped them in
(the new keyboard, its keymap, the seat switching to it) isn't pinned down; niri wasn't
tried (input tests never touch the live session).

## The bitrate policy: VBR with a quality floor (2026-12-02)

The bitrate follows the link (b5f3e95), and on a fast link that made VBR spend bits a still
screen doesn't need: its rate control drives the QP down while nothing moves, and each
keyframe grows with it (live: 1.4 → 3.8 MB at 56 Mbit/s). Measured with
`scripts/bench-server.sh` at 5120×1440 on loopback with `--rate 100` (the encoder at its
60 Mbit/s from the first refinement: the good-link case), a keyframe asked for every 5 s
(`KEYFRAMES=5`) and, at the end, the last picture decoded against a screenshot (`PSNR=1`,
RGB). "wallpaper": a real photo wallpaper with a 1600×900 terminal over it (`BG=`); "text":
a terminal full of text.

| Still screen, keyframes every 5 s | keyframes | PSNR | Mbit/s |
|---|---|---|---|
| wallpaper, VBR (before) | 0.26 → 1.14 → 1.39 → 1.74 → 2.07 MB, growing | 38.1 dB | 2.95 |
| wallpaper, QVBR `--qp 24` | 1.35, 2.18, then 0.73 → 0.61 MB | 32.9 dB | 1.82 |
| wallpaper, QVBR `--qp 18` | 2.07, 2.47, then 1.27 → 1.16 MB | 35.6 dB | 2.80 |
| wallpaper, CQP 24 | 1.14 MB each | 36.3 dB | 1.83 |
| **wallpaper, VBR, QP floor 24 (now)** | 0.26, then **1.14 MB each** | 36.3 dB | 1.90 |
| text, VBR (before) | 1.06, 0.46, 0.58, then 0.60 MB | 46.4 dB | 1.21 |
| text, QVBR `--qp 24` | 0.96, 0.61, 0.48, then 0.41 MB | 44.8 dB | 1.00 |
| **text, VBR, QP floor 24 (now)** | **0.46 MB each** | 45.8 dB | 0.87 |

| Moving (same setup) | VBR (before) | QVBR 24 | VBR, floor 24 (now) |
|---|---|---|---|
| typing, 40 keys, a screen of text | 0.72 Mbit/s, 46.3 dB | 0.72 Mbit/s, 46.5 dB | 0.43 Mbit/s, 45.8 dB |
| output in bursts (40 random lines a second) | 4.12 Mbit/s | 3.41 Mbit/s | 3.96 Mbit/s |

- **QVBR doesn't pay on Mesa.** The RX 9060 XT does `VA_RC_QVBR` (vainfo; Mesa rejects
  ICQ), with `global_quality` as a QP-like target (lower is better: 30 gave 41.6 dB on text
  where 24 gave 44.8), but at equal size it is the worst of the three on the wallpaper (35.6
  dB at 1.17 MB against CQP's 36.3 at 1.14), its rate control still drifts on a still screen,
  and each restart's first keyframe is its biggest (2.2–2.5 MB). The stash's VBR-vs-QVBR
  bench was not comparable: its keyframe requests were never served on a still screen (below).
- **VBR with a QP floor** (`qmin` = `--qp`, 24) keeps what VBR is good at (a bitrate that
  bounds bursts and follows the link) and stops it buying quality past QP 24: a still screen's
  keyframe stays at what CQP 24 needs (−45% on the wallpaper, −23% on text, and no longer
  growing), typing −40% bits. The cost: the video's still pictures are ~0.6–1.8 dB below
  what 60 Mbit/s VBR reached; with lossless tiles on (the Mac client) still regions are
  exact anyway. `--qp` lower raises the ceiling; `--rc qvbr` and `--rc cqp` remain.
- **A still screen ignored keyframe requests and new viewports.** The capture loop waited
  for damage with no deadline when no refinement, overview or tiles were due, so a keyframe
  asked for (after a loss, say) or a zoom on a still desktop waited for the next change on
  screen. Now the wait ends (within 20 ms) when one is asked for.
- **The client's cap** (Config, 0 lifts it): the bitrate follows the link under it, lowered at
  once. The Mac sets it to 4 Mbit/s while macOS calls the network expensive or constrained
  (a phone's hotspot, Low Data Mode; Network.framework's path monitor), or to
  `GLIDECAST_MAX_KBPS`; `GLIDECAST_DATA_SAVER=0` turns the data saver off. With tiles on
  there are no refinements, so a bitrate change makes one (the restart's keyframe) once the
  screen is still: before, the bitrate never adapted with tiles on. Measured (`CAP=4000`,
  the wallpaper, keyframes every 5 s): the encoder goes to 4 Mbit/s at once ("the client's
  cap 4.0"), the stream 1.90 → 1.27 Mbit/s. The cap bounds the average, not a keyframe: on a
  still screen the average stays far under it, the rate control lowers QP to the floor, and
  keyframes still reach QP 24's size (1.14 MB; Mesa's VBR doesn't hold a keyframe to the
  buffer). A data saver that also bounds keyframes would raise the QP floor with it.
- **Key to frame, against 854f918** (5120×1440, a screen of text, 40 keys, three rounds each,
  alternating): 10.50 / 6.28 / 6.18 ms p50 before, 10.47 / 6.53 / 6.13 ms now. The 10 ms runs
  happen to both servers alike, with the server's capture-to-sent doubled (9.2 ms against
  4.8): the desktop's GPU, not the code (likely its clocks after idling; the first run of a
  series).

## Scroll detection (2026-12-02)

`scripts/bench-server.sh` with lossless tiles, a terminal full of text (1920×1080), 40
Enters each scrolling it a line; `SCROLL=0` is without scroll detection (3630ff2).

| | tiles sent | tile bytes | last change → exact tiles, p50 | key to frame p50 |
|---|---|---|---|---|
| Enter every 300 ms, no scroll detection | 20 910 | 0.17 MB | 154 ms | 5.45 ms |
| Enter every 300 ms, scroll detection | 16 125 (+4 785 kept by 11 moves) | 0.09 MB | 157 ms | 5.52 ms |
| Enter every 60 ms, no scroll detection | 1 020 | 0.07 MB | 155 ms | 5.08 ms |
| Enter every 60 ms, scroll detection | 1 020 (+2 871 kept by 9 moves) | 0.07 MB | **7 ms** | 5.16 ms |

- Scrolling fast, text that scrolls stays exact: what was exact before moves with it at
  once (7 ms from the last change to the screen being exact, against the 150 ms of stillness
  tiles wait for), and only the lines scrolled in wait. Each move takes the server 3–6 ms
  (reading the region and checking each kept tile); frames merge Enters (52 rows: two lines
  a frame at 60 ms), and as the kept area shrinks (the new lines aren't tiles yet) the moves
  stop below a quarter of the region.
- Slower, the tile bytes halve (tiles kept need not be sent again), but only 11 of the 40
  scrolls were moved. Not the tiles queue (logged now, `GLIDECAST_VERBOSE`: every miss was
  "no shift"): each Enter leaves a blank line, and once the blank lines below the text were
  most of the screen, the rows left to vote were under a quarter of the region's, the rule
  then. Fixed below.
- Exact in the end either way: the probe's copy of the client's tile texture against a
  screenshot, 509 of 510 tiles pixel-exact in all four runs (the one that differs, the
  bottom-left, differs without scroll detection too).

### Scrolls over a mostly blank screen, and damage that changes nothing (2026-12-02)

Two changes to scroll detection: a shift needs half of the rows that vote (rows seen at most
twice in the old picture), at least 8, instead of a quarter of all the rows, so a few lines of
text over a blank screen scroll as well as a full one; and with no shift, the tiles damaged
whose pixels didn't change are kept by a move of nothing (a `TileCopy` with `dst_y` = `y`),
instead of being dropped and sent again 150 ms later. Every kept tile is still checked pixel
for pixel against the capture, so a wrong guess costs only the check. Same benchmark,
`LINGER=1000` (a second after the last key, for the final comparison):

| | tiles sent | moves / unchanged kept | tiles kept exact | tile bytes |
|---|---|---|---|---|
| Enter every 300 ms, before (c8172a2) | 16 125 | 11 / — | 4 785 | 0.09 MB |
| Enter every 300 ms, now | 2 946 | 20 / 20 | 17 964 | 0.07 MB |
| Enter every 60 ms, now | 1 020 | 12 / 0 | 3 306 | 0.07 MB |

- At 300 ms every Enter is handled: the first 20 (until the text has scrolled off the 20-line
  screen) as moves, the last 20 (a blank screen scrolling: whole-screen damage, nothing
  different) as unchanged. Tiles sent fall 5.5×.
- At 60 ms nothing changes much (12 moves, against 9): the tiles under the blank lines aren't
  at the client yet when the next Enter comes (a quarter of the region must be), so there is
  nothing to keep.
- Exact in the end: 509 of 510 tiles pixel-exact against a screenshot in both runs (the
  cursor's tile, bottom-left, differs, as before). Key to frame unchanged (4.2–4.7 ms p50).
- Not measured: the live niri desktop, where whole-window repaints with nothing different
  (a browser's, a GTK app's) should be the common case of "unchanged".


## Typing prediction (2026-12-02)

`scripts/bench.sh 40` with letters only (`KEYS=61,62,63,64,65,66,67,68`; BackSpace disarms),
headless sway and foot at 1920×1080, Tailscale's direct path:

| | key to screen p50 / p95 | guesses drawn | confirmed / wrong | key to guess drawn p50 |
|---|---|---|---|---|
| prediction on, as shipped (a8c7885) | 20.1 / 85.5 ms | 0 | 38 / 0 | — |
| prediction on, redraw on the key | 25.2 / 86.8 ms | 38 | 38 / 0 | 0.1 ms |
| `GLIDECAST_PREDICT=0` | 28.2 / 70.4 ms | — | — | — |

- As shipped, the predictor guessed every key after the first two and every guess was right,
  but none was ever seen: a guess waited for the next redraw, and that was the echo's
  picture, which also confirmed (and so erased) it. A key that makes a guess now redraws at
  once, and a guess not echoed within 400 ms is erased by a timer.
- "Key to guess drawn" is when the frame with the guess is submitted; it reaches the panel
  at the next refresh (≤ 8.3 ms at 120 Hz), not timed separately. Key to screen is the
  desktop's own picture and doesn't change with prediction (the runs differ by the path's
  noise). The point is the gap between the two, which grows with the round trip: not
  measured over a long path yet.

## Scrolling a terminal on niri (2026-12-02)

On the live desktop, two-finger scrolling over a terminal (foot running tmux, mouse on) did
nothing at times, while the sideways swipe (Super + a sideways wheel click, a niri binding)
worked; it seemed to work right after the viewer restarted. Not scroll detection: it
happened with it off on both sides.

`scripts/test-scroll.sh` drives a throwaway niri (nested in a headless sway; the desktop's
Mod+Wheel bindings and tmux's WheelUpPane binding) with the real client, its trackpad
scrolls going through what the window does with them (`--bench` keys f0000001–3), after
accented characters, a sideways swipe and Super. Every step scrolled tmux (copy mode, 25
lines back), and the probe's wheel did too whatever the axis events looked like (discrete
or not, wheel or finger source): niri takes the virtual pointer's wheel. The one way found
to make it do nothing is the pointer not being over the terminal: the wheel goes where the
pointer last was. The client keeps the pointer where winit last reported it, and after it
left the window (CursorLeft) that was (-1, -1), clamped to the desktop's top-left corner,
until the pointer moved again: a window brought back to the front under a still pointer
(⌘Tab, a Space switch) sent its scrolls there. Now, on the Mac, a scroll asks AppKit where
the pointer is over the window; a scroll with the pointer nowhere is dropped, not sent to
the corner.

Unconfirmed as the live cause. To see it live, `GLIDECAST_VERBOSE=1` on both sides: the
server logs every button, wheel and key it injects (with where the pointer is, keys and
buttons held, modifiers), the client what each scroll became (pan, clicks, and where on the
desktop). If the wheel arrives over the terminal and still nothing happens, it is the
application: a TUI that turned mouse reporting on (tmux's WheelUpPane then hands it the
wheel) and ignores it.

## The picture cache (2026-12-02)

`scripts/bench-stash.sh 12`: a throwaway niri nested in a headless sway (1920×1080, niri's
animations on at the desktop's slowdown 0.8), a terminal of different text on workspaces 1
and 2, the server on loopback and the probe with lossless tiles; the workspace switched 12
times, 1.5 s apart, through the nested niri's socket. Times are from just before
`niri msg action focus-workspace` (a process start included) to the probe getting the
message.

| | tiles sent | shown from the cache | action → cached picture up, p50 | action → settled, p50 |
|---|---|---|---|---|
| `STASH=0` | 6 630 | — | — | — |
| with the cache (20 ms wake-up) | 527 | 11 of 12 (510 tiles each) | 23 ms | 364 ms |
| with the cache, woken at once | 527 | 11 of 12 | **8 ms** (max 9) | 364 ms |

- The first switch has nothing cached yet; each one after shows the whole workspace at once
  (all 510 tiles) and finds all 510 still exact when niri's animation ends (~340 ms after
  the switch; settling waits for 80 ms without a frame changing most of the screen).
- The capture thread waited for news up to 20 ms at a time; it now has an eventfd that the
  niri events and a new viewport ring.
- The tiles in the end are exact against a screenshot (510 of 510; the nested niri's
  capture comes upside down, so the screenshot is turned over to compare).
- The real client against the same setup: switches shown from the cache, no errors; its
  picture wasn't compared (the upside-down capture).
- Memory: each kept workspace is a desktop-sized copy on each side (29 MB at 5120×1440),
  at most as many as fit in 128 MB (4 there, 8 at 1920×1080).
- Not measured: the live desktop, and a slow link (the video still carries the animation's
  frames, held behind the cached picture).


## Dragging niri's strip (2026-12-02)

A sideways swipe used to send Super + a sideways wheel click per 60 points (niri's
`focus-column-left/right` bindings): nothing moved under the fingers, then niri's animation
of a whole column arrived a round trip later. Now (feature bit 256) the server drags niri's
view as niri's own Mod + middle-button drag does, by as many desktop pixels as the fingers
moved, and the client draws its picture shifted by what niri's frames don't show yet.

`scripts/bench-strip.sh N`: the real client (`--bench`, key f0000004: 600 points in 400 ms at
the display's pace, then the fingers lift, back and forth) against a throwaway niri nested in
a headless sway at 144 Hz on the desktop (1920×1080, five terminals half a screen wide);
`DELAY=ms` adds that much each way through a UDP relay on the desktop (scripts/udp-delay.py).
8 swipes each:

| added round trip | the picture moves here | niri's picture moves | drawn ahead of niri's (p50 / p95) | lift to niri's picture showing it all |
|---|---|---|---|---|
| +0 (5 ms path) | 8.4 ms | 75 ms | 85 / 128 px | 161 ms |
| +30 ms | 8.3 ms | 101 ms | 115 / 157 px | 186 ms |
| +100 ms | 8.3 ms | 159 ms | 242 / 313 px | 256 ms |

- The picture follows the fingers within a frame of the swipe at any round trip; before,
  nothing moved until niri's own frames came (the middle column; the old path itself
  couldn't be timed in the nested niri, see below). The part the drag reveals is black until
  niri's picture of it arrives: at 1950 px/s, 85–240 px wide.
- niri moves by exactly what is sent: `scripts/test-strip.sh`, the probe dragging to fixed
  totals and holding each while a screenshot of the nested niri is matched against the first:
  200, 400, 600, 300, −200 all exact; let go, niri settles on a column.
- Which part of the drag a frame shows is told by time (a frame presented at P shows the
  movements sent before P minus one refresh). Checked against the pictures themselves (the
  client's texture dumped at each frame, GLIDECAST_DRAG_DUMP, its shift found by matching):
  in the nested niri off by a steady 30–100 px per drag, ahead or behind: a nested niri's
  frame times aren't vblank times. On a real output (niri draws right after a vblank for the
  next) the rule should hold within a frame; not measured, nor anything on the live desktop.
- niri's Mod only comes from a real keyboard: a Wayland virtual keyboard's keys go straight to
  the focused window and its modifiers never reach niri's bindings (smithay), which is why the
  Super + wheel path never worked in the nested niri either. The tests hold Super on the
  outer sway's keyboard, which the nested niri takes as a real one; the live desktop has the
  server's uinput keyboard.

## Recovering from a loss without a keyframe: what it would take (2026-12-02)

After a lost frame the client asks for a keyframe (~0.3–0.6 MB of text at 5120×1440, sent
reliably), and the picture freezes until it arrives. Reference-picture invalidation instead
encodes the next frame as a P frame against one the client is known to have (it acknowledges
frames), which costs a normal frame. Through ffmpeg's `hevc_vaapi` that can't be done:
`vaapi_encode` builds every picture's reference list itself (the previous frame; with
`-bf 0` and `--gop 0` nothing else is kept) and exposes nothing to name another reference or
mark one long-term. What the hardware and driver offer (`vainfo -a`, Mesa 26.3.1,
RX 9060 XT, HEVC Main, EncSlice):

- `EncMaxRefFrames l0=1 l1=0`: one reference per P frame, but any picture still in the DPB:
  Mesa's VA frontend (`picture_hevc_enc.c`) keeps the application's DPB (each surface listed
  in `reference_frames` stays, `VA_PICTURE_HEVC_LONG_TERM_REFERENCE` honoured) and takes the
  L0 reference from the slice's `ref_pic_list0`. So "the next frame against the last one the
  client acknowledged" is possible on this GPU.
- `EncIntraRefresh` rolling column / row / P frame: intra refresh instead of keyframes
  (ROADMAP phase 3½), also not exposed by ffmpeg.
- `EncRateControlExt`: up to 4 temporal layers (SVC, ROADMAP phase 6).
- `EncROI`: 32 regions with QP deltas; this one ffmpeg does expose (frame side data
  `AV_FRAME_DATA_REGIONS_OF_INTEREST`).

An own encoder on libva (the server already owns the dmabufs and the VPP crop/scale through
ffmpeg's VAAPI frames) would need: the config and context (RC mode, quality level, packed
headers), a pool of reconstructed surfaces as the DPB, VPS/SPS/PPS and slice headers written
by us (VA packed headers) with a short-term RPS that names the chosen reference (or
long-term pictures), POC bookkeeping, the coded buffer read back, and the client's
acknowledgements per frame id driving which reference to use (frames older than the last
acknowledged one evicted). ffmpeg's `vaapi_encode_h265.c` and `cbs_h265` are the model; roughly
1 500–2 500 lines, a few days, with VideoToolbox's handling of a P frame against an older
picture to verify (it must keep the DPB the RPS names). The same encoder then gives intra
refresh and temporal layers. Not built: this is the estimate asked for before building it.

## Loss repair: resends and parity, chosen by the round trip (2026-12-02)

Before, a lost video datagram lost its frame: the client dropped everything up to a keyframe
and asked for one, a whole picture (~230 KB of text at 1920×1080) on a reliable stream over the
same lossy link. Now (feature bit 2048, docs/protocol.md "Loss repair") the client asks for what
is missing and the server sends it again from the last second it keeps; parity (one XOR
datagram per k fragments) rebuilds a lost fragment without the round trip; `auto`, the default,
adds parity to every frame when the round trip is 20 ms or more and QUIC sees loss, and to
frames of a single datagram (typing's echo) at any round trip.

`scripts/bench-loss.sh`, on the desktop with nothing of the live session touched: a throwaway
headless sway (1920×1080 at 60 Hz, foot), and the server and `glidecast-probe` on loopback in a
network namespace of their own (`unshare -rn`) whose loopback has netem's delay and loss, each
way (so the round trip is twice the delay, and NACKs, acks and pings are lost too). The probe
takes frames out of the shared `Reassembler` as the client does, with its NACKs and waits.
`type`: 150 keys (x and BackSpace by turns), each 100 ms after the last was answered, timed from
the key to its frame out of the reassembler. `scroll`: foot printing 50 lines a second for 20 s
(30 frames a second of ~2.5 KB, 1–3 datagrams each). Columns: `off`, the probe doesn't offer
repair (what clients did before); `nack`, resends only; `fec`, parity on every frame and
resends; `auto`, the default.

Typing, key to frame, p99 (max), ms. The p50 is the same in every column (13.3–13.7,
33.2–33.6, 103.4–103.7 ms: the round trip and ~3 ms):

| round trip, loss | off | nack | fec | auto |
|---|---|---|---|---|
| 10 ms, 1% | 240 (243) | 35 (43) | 26 (30) | 23 (43) |
| 10 ms, 5% | 297 (320) | 54 (144) | 28 (30) | 35 (44) |
| 30 ms, 1% | 317 (317) | 63 (64) | 42 (183) | 42 (43) |
| 30 ms, 5% | 436 (436) | 65 (183) | 52 (55) | 77 (244) |
| 100 ms, 1% | 608 (617) | 119 (133) | 108 (110) | 110 (110) |
| 100 ms, 5% | 609 (613) | 136 (325) | 125 (126) | 126 (126) |

Without repair 4–16 frames of each run were lost and as many keyframes asked for; with it, none.
(The Mbit/s below are the video received, keyframes included, not the parity: that is one full
datagram per k fragments, and one per frame of a single datagram; ~0.3 Mbit/s at 30 such frames
a second.) The `auto` rows at 10 ms are with parity on single-datagram frames (the other columns
were measured before that was its rule; at 30 and 100 ms `auto` is `fec`).
A typing frame is one datagram, so a lost one is a lost frame, noticed only when something
comes after it: the server repeats a burst's last datagram 30 ms after it, so a resend comes a
round trip after that (63 ms at 30 ms). Parity is there already (padded to a full datagram: QUIC
put the frame and an unpadded parity in one packet, lost together, and nothing was rebuilt until
it was padded). Hence parity for single-datagram frames at any round trip.

Scrolling: frames a second (of 30), keyframes, Mbit/s, and the wait between pictures p99 (max), ms:

| round trip, loss | off | nack | fec | auto |
|---|---|---|---|---|
| 10 ms, 1% | 27.3, 10, 1.68, 289 (337) | 30.5, 1, 0.63, 72 (75) | 30.8, 1, 0.62, 42 (74) | 30.8, 1, 0.99, 42 (75) |
| 10 ms, 5% | 3.7, 62, 5.67, 411 (559) | 30.7, 1, 0.61, 73 (98) | 30.6, 1, 0.62, 64 (105) | 30.7, 2 (1 lost), 0.72, 76 (285) |
| 30 ms, 1% | 3.2, 57, 5.21, 575 (576) | 30.7, 1, 0.62, 42 (94) | 30.8, 1, 0.55, 38 (92) | 30.7, 1, 0.56, 42 (93) |
| 30 ms, 5% | 2.4, 32, 3.01, 1034 (1162) | 30.8, 1, 0.57, 93 (185) | 30.6, 1, 0.55, 92 (146) | 30.8, 1, 0.55, 87 (128) |
| 100 ms, 1% | 1.0, 21, 1.96, 1594 (2693) | 30.5, 1, 0.53, 43 (325) | 30.2, 1, 0.55, 100 (164) | 30.6, 1, 0.55, 100 (163) |
| 100 ms, 5% | 1.0, 9, 0.85, 3682 (4573) | 7.5, 5, 0.58, 3220 (4835) | 7.7, 3, 0.40, 601 (6424) | 8.4, 3, 0.41, 501 (6272) |

Without repair a scrolling terminal on a lossy link was a slideshow of keyframes (1–4 frames a
second at 5%, or at 1% from 30 ms up), each lost frame costing a 230 KB keyframe that itself
crossed the lossy link; with it, all 30 frames a second and the first keyframe only, at a
third of the bitrate. The one case still broken is 100 ms with 5% loss: the server sends its
30 frames a second (~0.5 Mbit/s) and the probe gets 8; at that loss QUIC's congestion window
(loss-based: Cubic) carries about that much, so datagrams wait or are dropped at the sender
whatever repair asks for, and the keyframe after a loss takes seconds. That wants delay-based
congestion control (ROADMAP, phase 6), not more repair.

Two things the runs found on the way. The probe, the client and the server read their control
stream inside a `select!`, and reading a message isn't cancel-safe: a message half arrived (its
bytes come in pieces on a lossy link) was dropped when another branch won, and the stream's
framing with it ("bad message length", the session gone). Each now reads it in a task of its
own (`net::reader`). And the client gave up on a frame twice the round trip plus 60 ms after it
went silent: at 30 ms and 5% loss that left no time for a second try at a resend, so a frame
in ten that would have been repaired became a keyframe; with repair it now waits for three tries
(5.5 round trips + 30 ms), still far less than a keyframe costs on such a link.

## A weak link: degrading in order, and background motion (2026-12-02)

`scripts/bench-loss.sh` with netem's `rate 5mbit limit 200` and 30 ms (no loss), the terminal
flooding random base64 (27 lines 20 times a second: most of the screen new every frame), 40 s;
`nodegrade` is `GLIDECAST_DEGRADE=0`. The video wants far more than the link carries: the
pacer finds the link, but the encoder's bitrate changes only when the screen goes still (a new
bitrate is a new encoder and a keyframe), so during the flood capture is held back and frames
come late and unevenly. The one way to cut the bitrate at once is the frame rate: VAAPI's VBR
budget is per frame (the bitrate over the frame rate it was opened with), so fewer frames are
fewer bits.

| 5 Mbit/s, 30 ms | frames/s | keyframes | capture → received p50 / p95 / p99 ms |
|---|---|---|---|
| whole view, nodegrade | 7.0 | 6 | 286 / 466 / 595 |
| whole view, degrade | 10.4 | 6 | 60 / 250 / 691 |
| 960×540 viewport + overview, nodegrade | 14.9 (overview 7.5) | 3 | 65 / 227 / 545 |
| 960×540 viewport + overview, degrade | 16.7 (overview 5.3) | 4 | 60 / 103 / 229 |

With the overview the ladder went overview 2 fps, overview off, 30 fps, 15 fps (and back up to 30
later); the whole view went to 30 and 15 fps and then 3/4 and 1/2 resolution. Earlier versions
measured on the way: stepping down after a single window behind (a keyframe's burst is one)
oscillated (30 → 60 → 30 fps, 75% → 50% → 75%) and with the viewport made it worse (p95 142 →
316 ms, 9 keyframes in 40 s, each size change one); hence two windows in a row for a step, four
for a smaller picture, and 15 s before a larger one. Still poor in absolute terms: on this link
the flood gets 10–17 frames a second, and the encoder's bitrate following the link during motion
(without a keyframe) would do more than any of this.

Repair on such a link: the client's loss reports used to be the pacer's signal to slow down, and
repaired frames are no longer lost, so a NACK now counts as a loss for pacing (only while the
pacer has a backlog, as before). Parity is off while the round trip shows a queue (that loss is
ours: parity every 3 fragments was going out at 36% lost); it still comes on when the queue has
just drained and the loss count is high, which costs some.

Background motion: `WORK=spin` (a clock of nanoseconds redrawn every 5 ms at the bottom of an
otherwise still terminal, no input; 60 Hz sway, 10 ms): at the full rate 31.0 frames a second,
0.20 Mbit/s; at most 30 fps without input (the default, `GLIDECAST_QUIET_FPS`): 20.9 frames a
second, 0.13 Mbit/s (the clock's ~31 updates a second fall on a 30 fps grid every other slot).
`WORK=typespin`, typing with that clock in a corner: 31.0 and 29.8 frames a second, as the keys
keep it at the full rate (key-to-frame times mean nothing there: the clock's frames answer too).

## BBR under QUIC, the bitrate during motion, and the focused window (2026-12-03)

### Congestion control: BBR instead of Cubic

Video datagrams are congestion controlled by QUIC too, and Cubic's window shrinks with every
loss, random or not. quinn's BBR (`congestion::BbrConfig`, BBRv1 after Chromium's) paces at the
bandwidth it measures and doesn't take random loss for congestion. It is now the default on both
sides; `GLIDECAST_CC=cubic` brings Cubic back. `scripts/bench-loss.sh` as above (netem both
ways, `auto` repair, 150 keys, 20 s of scrolling), run one after the other on the same tree:
`cubic`, `bbr` (BBR alone), and `bbr+` (BBR, and the encoder restarted for a higher bitrate
only at twice the current one, see below).

Typing, key to frame p99 (ms); the p50 is the round trip and ~4 ms in every column:

| round trip, loss | cubic | bbr | bbr+ |
|---|---|---|---|
| 10 ms, 1% | 16.7 | 22.4 | 28.4 |
| 10 ms, 5% | 36.4 | 44.6 | 28.2 |
| 30 ms, 1% | 39.8 | 64.2 | 35.0 |
| 30 ms, 5% | 75.5 | 154.5 | 40.6 |
| 100 ms, 1% | 108.0 | 107.8 | 106.3 |
| 100 ms, 5% | 225.7 | 126.9 | 110.6 |

Scrolling (a terminal at 30 frames a second): frames a second, keyframes, wait between pictures
p99 (max) ms:

| round trip, loss | cubic | bbr | bbr+ |
|---|---|---|---|
| 10 ms, 1% | 30.8, 1, 63 (75) | 30.6, 1, 70 (73) | 30.8, 1, 37 (74) |
| 10 ms, 5% | 30.4, 1, 78 (126) | 30.8, 1, 74 (132) | 30.7, 1, 73 (126) |
| 30 ms, 1% | 30.7, 1, 63 (87) | 30.7, 1, 35 (64) | 30.7, 1, 35 (94) |
| 30 ms, 5% | 11.8, 25, 729 (1178) | 31.2, 1, 64 (119) | 31.8, 1, 94 (130) |
| 100 ms, 1% | 30.5, 1, 36 (134) | 30.9, 1, 34 (163) | 30.8, 1, 34 (162) |
| 100 ms, 5% | 7.3, 3, 401 (6931) | 30.9, 1, 133 (134) | 30.9, 1, 133 (294) |

The stall at 100 ms and 5% is gone: 7.3 → 30.9 frames a second, the longest wait 6.9 s → 0.3 s.
(Cubic at 30 ms and 5% was 30.7 frames a second in the run of 2026-12-02; here 11.8 with 25
keyframes, the input tests running on the desktop at the same time: noisy, but the same way
Cubic fails.) BBR alone made typing's p99 worse at 30 ms: on this unthrottled path BBR's window
grows, the pacer follows it (window / round trip) up to 93 Mbit/s, and the encoder's bitrate
followed in 25% steps, each a new encoder and a keyframe in the middle of typing (five in a run).
Now a higher bitrate takes a new encoder only at twice the current one (or the most allowed),
a lower one still at a quarter less (`bbr+`): 2–3 keyframes a run, and every typing p99 at or
under Cubic's from 10 ms 5% up. A clean path (5 ms, no loss): typing p50 8.18 (cubic), 8.15
(bbr), 8.33 ms (bbr+), p99 9.5, 12.0, 10.2; within one run's spread of each other. Scrolling
30.8 frames a second in all three.

The weak link (5 Mbit/s, 30 ms, the flood of text, as in the previous section) doesn't change:
12.6 (cubic) and 12.5–12.7 (bbr+) frames a second, capture to received p50 98–108 ms, p95
264–359 ms, the ladder going to 15 fps and 50%.

### The bitrate during motion: what the encoder honours, and a trim that didn't help

A VAAPI encoder takes a new bitrate only by restarting with a keyframe. What it does honour per
frame is regions of interest (frame side data; hevc_vaapi passes them to Mesa as QP deltas).
Offline, on a recorded flood of random text (1920×1080, 8 s, `roi-test`-style, Mesa 26.3,
ffmpeg 9.0.2), with the server's VBR settings (qmin 24, maxrate 1.5×, a ~100 ms buffer):

| | bytes |
|---|---|
| VBR 10 Mbit/s | 43.1 MB |
| VBR 3 Mbit/s | 42.6 MB |
| VBR 10 Mbit/s, the whole picture +12 QP | 19.2 MB |
| VBR 3 Mbit/s, +12 QP | 18.8 MB |
| CQP 24 / 30 / 36 / 42 | 43.3 / 30.6 / 19.4 / 10.6 MB |

So on content that changes everywhere Mesa's VBR hardly limits anything: 3 Mbit/s asked gives
~43 Mbit/s, the same as its QP floor (CQP 24); the bitrate the server sets matters little for
motion, and a QP offset per frame is the knob that works (about half the bits per 6 QP, no
keyframe). `crates/server/src/trim.rs` moves such an offset (up to +15) by what the encoder makes
against the link's target and by how long capture waits for the link. On the 5 Mbit/s link it
did not help, two runs each:

| 5 Mbit/s, 30 ms, flood | frames/s | capture → received p50 / p95 ms |
|---|---|---|
| no trim | 12.7, 12.7 | 99 / 276, 103 / 359 |
| trim | 12.2, 12.1 | 123 / 1128, 133 / 1094 |
| trim, the ladder only once the trim is spent | 12.8 | 205 / 3669 |

The offset reached +12–15 (ffmpeg's debug log shows the regions reaching the encoder) and the
frame rate didn't rise; the bits the trim measured stayed at 6.8–6.9 Mbit/s whatever the offset,
while the probe received ~2.7. Not understood yet; the trim is off unless GLIDECAST_TRIM=1. The
pacer is the other limit here: it carries ~2.7 of the link's 5 Mbit/s (it cuts on a growing round
trip, and netem's 200-packet queue is 400 ms deep).

### More quality in the focused window

Mesa honours a region under VBR (the offline clip at 2 Mbit/s, a 960×540 region at −10 QP:
42.9 dB inside against 37.2 without, the rest 38.2 against 37.6; at 4 Mbit/s 43.0 against
42.2, the rest 41.7 against 42.6). The server gives the focused window GLIDECAST_FOCUS_QP (6) QP
better than the rest. Where it is: niri 26.04's IPC gives the focused tile's size, and a place
only for floating windows; the server finds niri's focus ring on the captured picture
(`crates/server/src/focus.rs`): in a row, a run of bright bluish pixels starting at the left
ring's outer edge and one ending at the right ring's, the tile's width and two equal ring
widths apart; then, in a column through each ring, a run as tall as the tile, both giving the
same top. Every 250 ms and when the focus changes; no ring found, no region.
`scripts/test-focus.sh` (a nested niri in a headless sway, 2560×1080, four tiled foots and a
floating one, each with a background of its own, a 3 px gradient ring as the live config has,
focus moved with `niri msg`; the truth is the box of the focused foot's background in a
screenshot) found two faults on the way: a window whose background is bluish merged with its
ring's run (hence outer edges, not run lengths), and a floating teal window made a false pair
(hence the second column). After them, three runs: tiled windows 24 of 24 exact to the pixel.
The floating window: 0 of 3; niri's IPC said y 480 where the screenshot showed 200 (x right),
and once the ring was found at 480 too; not understood, so IPC's floating place is only a hint
of where to look. Not measured: the quality gained in the focused window on the live desktop,
and the cost of the lookups there (a row and two columns of the picture read back every
250 ms while frames come).

## Strip drags measured, the bitrate during motion explained, the pacer, niri's own ring (2026-12-03, later)

### Strip drags: each frame's tag measured on the picture

Until now a frame's strip tag (how much of the drag its picture shows) came from its timing:
the movements sent one refresh before it was presented. In the nested niri that was off by a
steady amount. Now the server measures it (`crates/server/src/shift.rs`): niri moves every
tile by the same whole number of pixels, so six rows across the middle of each frame are the
previous frame's rows shifted; the shift is searched within 160 px of what the timing says,
comparing edges (a pixel unlike its left neighbour, the pair compared, so a shift a pixel off
inside a run doesn't match too), taken when over half of them match exactly and clearly more
than any other shift, and added up from the picture the drag began on (the input thread rings
the capture's bell when a drag begins, so that picture is the last one before niri moves).
Frames drawn after the drag was let go carry all of it (what moves then is niri settling).
Where no clear shift is found, the timing's tag stands in.

`MOVE=1 scripts/test-strip.sh`: the probe drags a nested niri (1920×1080 at 144 Hz, five
terminals of text) out to 600 px and back to −300 in steps of `STEP` px every 8 ms, three
drags; the server dumps eight rows of every tagged frame (`GLIDECAST_STRIP_DUMP`), and each is
matched against a screenshot taken before the drag for what it really shows:

| | frames checked | measured tag: exact while dragging | timing's guess: off by (p50 / max) |
|---|---|---|---|
| 1000 px/s (STEP 8) | 102, 115, 115 | 100%, 100%, 100% | 16 / 16 px |
| 3000 px/s (STEP 24) | 43, 45, 45 | 100%, 100%, 100% | 48 / 48 px |

The timing's error here is one refresh's worth of travel plus one step, the same every
frame: the "steady 30–100 px" of the swipes measured on 2026-12-02 was this at their speed.
Frames after the let-go are off by up to 4 px (1000 px/s) and 12 px (3000 px/s): that is niri
settling, which the client is meant to show as it comes. The client is unchanged. Not
measured: the reads' cost on the live 5120-wide output (six rows a frame, only while a drag
is tagged), and the live desktop.

### The bitrate during motion: VBR is already at its highest QP

The trim (a QP offset on the whole picture, per frame) did nothing live, and now it is clear
why. A frame log (`GLIDECAST_FRAME_LOG=1`: each frame's size, the pacer's rate and backlog)
and a fixed offset, on the flood of text (1920×1080, unlimited link, ~18 frames a second,
mean P-frame):

| encoder | offset 0 | offset +12 |
|---|---|---|
| VBR 10 Mbit/s (the default) | 43.4 kB | 42.3 kB |
| VBR 2 Mbit/s | 41.8 kB | 41.3 kB |
| VBR 2 Mbit/s, qmax 51 or qmin 1 | 6.46 Mbit/s | 6.25 Mbit/s |
| VBR 50 Mbit/s | 118.4 kB | 104.6 kB |
| CQP 30 / 40 / 51 | 19.7 / 17.7 / 6.2 Mbit/s received | |

ffmpeg's debug log shows the region reaching the driver on every frame (`ROI: ... -> +12`).
But the encoder asked for 2 or 10 Mbit/s makes what CQP 51 makes: on content that changes
everywhere, at ~18 frames a second, VBR is already at the highest QP there is, and an offset
can't go past it. (The offline clip of 2026-12-03 sat at its QP floor of 24, where +12 halves
the bits; the live flood doesn't.) So during such motion only fewer frames or fewer pixels cut
the bits, which the ladder already does; the trim is removed (`crates/server/src/trim.rs`).
A side finding: VBR's budget per frame assumes the configured 60 fps, so at 18 it gives each
frame less than the link allows; telling the encoder the real frame rate would mean a new
encoder (a keyframe) per change.

### The pacer on the 5 Mbit/s link

Why the pacer carried ~2.7 of 5 Mbit/s, from the logs: every loss report cut it by 30%, and
the reports were not congestion. quinn sends datagrams in batches of up to 10 (GSO, ~12 kB);
on the netem link a batch arrives in one piece after 20 ms, and the client's 20 ms "a frame's
tail went silent" rule asked for fragments still on their way (the server's log: no gap over
8 ms between fragments it sent; the probe's: silent 20–23 ms after fragment 9 of 31; QUIC
counted 0 packets lost). Each such NACK was a loss, and a cut. The link itself carries 4.8
Mbit/s of UDP (a 1200-byte blaster through the same netem).

Changes (`crates/server/src/pace.rs`): a loss cuts only when the round trip shows a queue (25
ms and half the path's own over it); a queue cuts to 90% of what the path carried that second
(what QUIC sent, less what went into the growing queue), at least 15%, in one second (it took
two); the rate grows only while it is used (backlogged, or over half of it sent), so it can't
climb unused to 20 Mbit/s and let the next burst fill a queue the pacer doesn't see (a first
try without that: p95 1.8–3.5 s); a burst unpaced is at most 10 ms of the rate (was 32 kB, 51
ms of this link).

`scripts/bench-loss.sh`, `RATE=5mbit RTTS=30 LOSSES=0 WORK=flood SECS=40` (the ladder on):

| 5 Mbit/s, 30 ms, flood | frames/s | capture → received p50 / p95 ms |
|---|---|---|
| before (this session, five runs) | 10.8–12.6 | 101–150 / 250–877 |
| before (2026-12-03, earlier, four runs) | 12.5–12.7 | 98–108 / 264–359 |
| after (three runs) | 12.3, 12.4, 12.3 | 70 / 157, 70 / 170, 72 / 171 |

Latency falls by a third (p50) and half (p95); the frame rate doesn't rise. Not the pacer's
doing any more: the ladder settles at 15 fps and half resolution (~21 kB a frame, ~2.5 Mbit/s)
and the pacer carries all of it with ~15–25 ms of round trip to spare; the 25 ms threshold is
what keeps a GSO batch from reading as a queue. More frames on this link need the ladder to
try a step up again (75% resolution is ~4.5 Mbit/s of this flood, at the edge), not tried.
Elsewhere, the same runs: typing on a clean 5 ms path p50 8.11 and 8.25 ms (before 8.15–8.33),
p99 9.8 and 9.0; at 30 ms and 5% loss typing p99 40.5 ms (before 40.6), a scrolling terminal
31.1 frames a second (31.8); at 100 ms and 5% typing p99 126.6 ms (before 110.6; one run
each, the p50 104 both times) and scrolling 31.0 frames a second (30.9), its longest wait
456 ms (294).

### niri's own focus ring

The detector took "bright and bluish" for niri's active ring. Now it reads the ring from
niri's config (`crates/server/src/focus.rs`: the niri behind the socket, its `-c` or
NIRI_CONFIG or ~/.config/niri/config.kdl, read again when it changes): `active-color` or
`active-gradient` (sRGB: every ring pixel lies on the line between its two colours, within
28 a channel; another colour space, 56), `off` (no lookups); with no config, the bluish rule.
With the ring's own colours a false pair of runs is rare enough that one tile-tall column
(left ring or right) confirms it: the other may be under a floating window.

The floating window's disagreement (IPC y 480, the screenshot 200): a nested niri's output is
Flipped180, its pictures upside down in its buffers, and the server captures them so; grim
turns them back. IPC was right: the ring in the capture was at 1080 − 200 − 400 = 480. The
capturer now keeps each output's transform, IPC's floating place is turned with it, and the
test's truth is turned the same way. (Tiled windows are centred vertically, so the flip never
showed there.)

`scripts/test-focus.sh` now uses the user's ring and its surroundings (modules/niri/niri.kdl in
the dotfiles: 3 px, `#7fc8ff` fading into `#957fb8` at 45° relative to the workspace view,
rounded corners of 10 with clip-to-geometry, the shadow, struts, foots at 0.88 alpha with
niri's blur behind; the truth is the foot's background within 31 a channel); `RING=` another
gradient:

| | old detector | new |
|---|---|---|
| the user's ring, 9 steps (4 tiled positions, floating, back) | 4 of 9 | 27 of 27 (3 runs) |
| an orange ring (`#ff9e64` → `#e46876`) | 0 of 9 | 9 of 9 |

The old detector's misses with the user's ring: the floating window covering one side of a
tiled tile's ring (it wanted both columns) and the floating window itself (the flip).
