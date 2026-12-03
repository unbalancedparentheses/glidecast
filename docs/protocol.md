# glidecast protocol, version 1

The client and server talk QUIC (RFC 9000) with TLS 1.3, ALPN `glidecast/1`, by default on
UDP port 7420. The code is `crates/proto/src/wire.rs` (messages, fragments, reassembly) and
`crates/net` (QUIC settings, certificates); this document says the same in prose. Integers
are little-endian. Times are microseconds on the writer's monotonic clock.

Version 1 is the first video version (ROADMAP phase 3): the server streams its whole output,
the client scales it locally. The parts that later phases add (viewports, an overview stream,
lossless tiles, FEC) have their numbers reserved below so they slot in without a redesign.

## Security

Both sides have a self-signed certificate, made on first run, in `~/.config/glidecast/`
(`$XDG_CONFIG_HOME/glidecast`; `%APPDATA%\glidecast` on Windows): `server.cert.der` /
`server.key.der` on the server, `client.cert.der` / `client.key.der` on the client. Trust
is by SHA-256 fingerprint of the certificate, as with ssh host keys:

- **The client pins the server.** `--fingerprint HEX` gives it; without the flag the client
  looks the server up in `known_servers` (`host:port fingerprint` per line), and if it is not
  there, trusts the first fingerprint it sees and writes it down (trust on first use). A
  different fingerprint later fails the handshake.
- **The server admits only known clients.** Every client presents its certificate (mutual
  TLS); after the handshake the server looks its fingerprint up in `authorized_clients` (one
  per line, a comment after it). An unknown client gets an `Error` naming its fingerprint and
  the connection closes; `glidecast-server allow FINGERPRINT` adds it.
  `glidecast --fingerprint-self` prints a client's own.

- **Pairing with a PIN** instead of copying fingerprints. `glidecast-server pair` arms it
  for two minutes (a `pairing` file, mode 0600, with a six-digit PIN and its expiry) and shows
  the PIN. A client the server doesn't know may then, on its control stream, send `Pair`
  (type 8, both directions: a step byte and its data) instead of Hello: SPAKE2 (Ed25519)
  with the PIN as the password and the client's and server's certificate fingerprints as
  the identities (step 0: the client's message; 1: the server's, then HMAC-SHA256(key,
  "server" ‖ exporter); 2: HMAC-SHA256(key, "client" ‖ exporter); 3: done), where the
  exporter is 32 bytes of the TLS session's keying material (label "glidecast pairing").
  Each side proves it derived the same key in this TLS session, which only the PIN's holder
  can: a man in the middle has other certificates on each side, gets one online guess and
  nothing to try offline. Any outcome disarms pairing. On success the server appends the
  client's fingerprint to `authorized_clients.paired` (its own file, so a read-only
  `authorized_clients` from Home Manager stays as it is; both are read) and the client
  writes the server's to `known_servers`.

TLS 1.3 proves each side holds the private key for the certificate it shows; the pinned
fingerprints say whose keys those are. There is no CA and no hostname check. The server
injects input into a desktop session, so client authentication is not optional. Run it on a
private network (Tailscale) as well; the protocol does not rely on that.

## Connection layout

| What | QUIC channel | Direction | Opened by |
|---|---|---|---|
| Control: hello, config, pings, stats | bidirectional stream, kind 1 | both | client, first |
| Input: pointer, buttons, scroll, keys | unidirectional stream, kind 2 | client → server | client |
| Input, as datagrams (if agreed) | datagrams, kind 2 | client → server | — |
| niri's events (if agreed) | unidirectional stream, kind 6 | server → client | server |
| Lossless tiles (if agreed) | unidirectional stream, kind 5 | server → client | server |
| Clipboard (if agreed) | unidirectional stream, kind 8, one each way | both | the side with the first copy |
| Notifications (if agreed) | unidirectional stream, kind 9 | server → client | server, with the first |
| Cursor: shape, position | unidirectional stream, kind 3 | server → client | server |
| Video | datagrams, kind 0 | server → client | — |
| Video parity (if agreed) | datagrams, kind 1 | server → client | — |
| Video fragments to send again (if agreed) | datagrams, kind 3 | client → server | — |
| Video, reliably (keyframes) | one unidirectional stream per frame, kind 7 | server → client | server |

Each stream begins with one byte, its kind. Reserved kinds: 4 viewport updates (phase 4).

Features are agreed in the handshake: `Hello.features` is what the client can do,
`Welcome.features` what the server will do of it. Bit 1: input as datagrams. Bit 2: niri
through the server (below); the server sets it only if it finds niri's socket for the
compositor it captures. Bit 4: the overview stream (video stream 1, below). Bit 8: lossless
tiles (below). Bit 16: the clipboard (below); the server sets it only if it reaches the
desktop's clipboard. Bits 32 and 64: scrolling tiles and the picture cache (below). Bit 128:
the desktop's notifications (below); the server sets it only if it can watch its session
bus. The byte is full: bits 256 and up are a second byte, appended to Hello (after
refresh_hz) and to Welcome (after the Ethernet address); absent, 0. Bit 256: strip drags
(below; with bit 2). Bit 512: single windows (below; with bit 2); the server sets it only if
niri's screencast service is on its session bus. Bit 1024: the pointer onto single windows
as points of their pictures (`WindowPointer`, below; with bit 512); not from a view-only
server. Bit 2048: loss repair (below).

### Session

1. The client opens the control stream and sends `Hello` (protocol version, the codecs it
   can decode, a name). It opens the input stream.
2. The server checks the client's fingerprint, then the version (must be equal), and answers
   `Welcome` (version, the desktop's size, the output's name), then `StreamStart` for stream
   0 (codec, the picture's size, the desktop region it shows). Capture starts only now and
   stops when the connection closes: an idle server captures nothing.
3. Video datagrams flow. The client pings about every 500 ms; it sends `KeyframeRequest`
   after a loss and `ClientStats` once a second. The server sends `ServerStats` once a second.

One client at a time: a new client replaces the current one.

The first frame goes out at once, whatever the damage (a plain copy, not one that waits for
the screen to change), and so does a frame for each new `KeyframeRequest`: a client with
nothing to show doesn't wait for the desktop to move.

### Losing the connection

QUIC keeps the connection alive (a keep-alive every 2 s, closed after 10 s of silence) and
lets the client's address change under it (migration: a new Wi-Fi network, a relayed path
becoming direct). When it dies anyway (sleep, a long outage, the server restarted), the
client keeps its window and last picture, dimmed, says "reconnecting… N s" and why, and
connects again: after 0.2, 0.5, 1 and 2 s, then every 3 s, for as long as it takes. It
treats 5 s without a pong (pings go every 500 ms) as dead, without waiting for QUIC's idle
timeout. On waking from sleep (the wall clock jumped ahead of the monotonic one) it moves to
a fresh socket at once (explicit migration) and reconnects if nothing comes back within
2 s; a client already retrying retries at once. A new session starts as the first did
(Hello, Welcome with the desktop's size, a keyframe), and the niri event stream starts over
with niri's full state. Input made while disconnected is dropped, not replayed, and keys and
buttons held are forgotten (the server's virtual keyboard and pointer go with the old
session). Only the first connection failing, or a refusal that retrying can't fix (not
authorized, another protocol version, a certificate that isn't the pinned one), ends the
client.

The server keeps the capture and encode pipeline of a session that ended for 60 s, and
hands it to the next client, with a keyframe, instead of starting it again.

## Messages on streams

Each message is `u32 length` (of what follows), `u8 type`, then the body. Strings are a
`u16` byte count and UTF-8. A receiver ignores bytes after the fields it knows (so a minor
addition can append fields); an unknown type is an error. Messages are at most 1 MiB.

| Type | Name | Body | Direction |
|---|---|---|---|
| 1 | Hello | u16 version, u8 codecs (bits: 1 H.264, 2 HEVC, 4 AV1; the server uses the one it is set to if the client has it, else HEVC, else H.264), str name, u8 features (bits: 1 input datagrams, 2 niri; absent is 0), u16 refresh_hz (the client's display; 0 or absent: unknown), u8 features >> 8 (absent is 0) | c → s |
| 2 | Ping | u64 client_us | c → s |
| 3 | KeyframeRequest | u8 loss (1: something was lost, so slow down; 0: nothing decodable yet), u16 stream (absent: 0) | c → s |
| 8 | Pair | a step byte, then its data (Security, pairing) | both, before Hello |
| 4 | Config | u32 bitrate_kbps (the most the video may use; 0 = no cap), u16 max_fps (0 = unchanged) | c → s |
| 5 | ClientStats | u32 frames, u32 lost, u32 latency_us (median), u32 decode_us | c → s |
| 6 | Viewport | u32 source x, y, w, h (desktop pixels), u32 width, height (the pixels it is shown with) | c → s |
| 7 | NiriRequest | JSON, to the end of the message (a request for niri's IPC socket) | c → s |
| 9 | WindowOpen | u64 window (niri's id) | c → s |
| 10 | WindowClose | u16 stream | c → s |
| 11–31 | reserved | | c → s |
| 32 | Welcome | u16 version, u32 width, u32 height, str name, u8 features (those of Hello's it uses; absent is 0), 6 bytes: the Ethernet address of its default route (for Wake-on-LAN; zeros or absent: none), u8 features >> 8 (absent is 0) | s → c |
| 33 | Pong | u64 client_us (echoed), u64 server_us | s → c |
| 34 | StreamStart | u16 stream, u8 codec, u32 width, u32 height, u32 source x, y, w, h, u32 from_frame (the first frame id it applies to; absent is 0) | s → c |
| 35 | ServerStats | u32 frames, u32 bytes, u32 capture_us, u32 encode_us, u32 keyframes, u32 rate_kbps (pacing), u32 target_kbps (the encoder's), u32 tile_bytes (lossless tiles), u32 display_off (1: the output's display is powered off; trailing fields absent are 0) | s → c |
| 36 | Error | str message (the connection closes after it) | s → c |
| 37 | NiriReply | JSON, to the end: niri's answer to the oldest unanswered NiriRequest | s → c |
| 38 | Tiles | u32 frame, u32 raw_len, then to the end the next piece of the zstd stream (below) | tiles (kind 5) |
| 39 | TileCopy | u32 frame, u32 x, y, w, h (the rows to move), u32 dst_y (where they land), u32 count, count × u32 tile index (the tiles to show) | tiles (kind 5) |
| 40 | TileStash | u32 frame, u64 save, u64 load (niri workspace ids; 0: none), u8 hold | tiles (kind 5) |
| 41 | TileSettle | u32 frame, u32 count, count × u32 tile index (the tiles to show) | tiles (kind 5) |
| 42 | WindowStream | u16 stream (0: none was given), u64 window, u8 open, str reason | s → c |
| 64 | PointerMotion | f32 x, f32 y (desktop pixels) | input |
| 65 | Button | u32 evdev code (0x110 left, 0x111 right, 0x112 middle), u8 down | input |
| 66 | Scroll | u8 axis (0 vertical, 1 horizontal), f32 value (≈ pixels, + is down/right), i32 discrete (wheel clicks, 0 for a trackpad) | input |
| 67 | Key | u32 X keysym, u32 evdev code (0 if unknown), u8 down | input |
| 68 | StripDrag | u8 gesture, u8 end, f32 total (desktop pixels, + moves the picture right) | input |
| 69 | WindowPointer | u16 stream, f32 x, f32 y (pixels of that window stream's picture) | input |
| 96 | CursorShape | u32 serial, u16 hot_x, hot_y, width, height, RGBA premultiplied | cursor |
| 97 | CursorPosition | f32 x, f32 y, u32 serial (0: hidden) | cursor |
| 98 | NiriEvent | JSON, to the end: one line of niri's event stream | window manager (kind 6) |
| 99 | Clipboard | str mime (`text/plain;charset=utf-8` or `image/png`), then the data to the end; up to 32 MiB | clipboard (kind 8) |
| 100 | Notification | str app, str summary, str body (plain text), u8 urgency (0 low, 1 normal, 2 critical), u64 window (niri's id of the sender's window; 0: not known), then a PNG icon to the end (none: empty) | notifications (kind 9) |

Keys go by keysym, as in VNC: the client sends what was typed and the server finds a key
producing it on its own keymap, so the two layouts don't have to match. Coordinates are in
the desktop's pixels whatever the picture's size, so they stay valid when the stream is
scaled (phase 4).

`StreamStart.source` is the desktop region the stream shows, and width × height its size in
pixels. At first it is the whole desktop at 1:1. The client says what it shows with
`Viewport` (whenever its zoom, pan or window changes, at most every 100 ms): the region of
the desktop on screen and how many device pixels it covers. The server then crops to that
region and scales it to that size (never up: at most 1:1), on the GPU before encoding, and
answers with a `StreamStart` naming the first frame id encoded that way, so frames (which
travel as datagrams) and the region they show can't get out of step. A new crop is free
(the scaler reads it from each frame); a new size restarts the encoder with a keyframe, so
the server keeps its size for changes under a tenth (panning, small zooms). It sends a frame
of the new region at once, damaged or not. The client draws each picture into its region of
a desktop-sized texture; what lies outside keeps its last picture.

**The overview** (feature bit 4). While the viewport is not the whole desktop, the server
sends a second video stream, number 1: the whole desktop scaled to about 1280×360 pixels'
worth (at most half size each way), at most 10 frames a second, at ~1 Mbit/s, from its own
encoder and the same captures, each frame after the main picture's and only when the screen
changed since the last. It starts with a keyframe and a `StreamStart` for stream 1 when the
view first leaves the whole desktop, and stops when it is the whole desktop again. Stream 1
has its own frame ids, losses and keyframe requests (`KeyframeRequest.stream`). The client
draws each overview picture into the whole desktop texture and the last main picture over
it again, so the viewport stays sharp while what lies outside is at most ~100 ms old:
zooming out or panning shows the desktop as it is now (blurred until the main stream's
picture of the new view arrives), not as it was when the view left it.

The cursor stream exists for compositors that can capture the cursor on its own (the
ext-image-copy-capture cursor session). niri 26.04 can't, so today's server sends neither
shape nor position, captures the picture without the cursor, and the client shows its own
pointer.

**No main picture.** A `Viewport` of 0 × 0 pixels (with bit 512) says the client shows no
main picture, only single windows: the server captures and encodes nothing for stream 0 (or
the overview) until the next `Viewport`, which it takes as usual, with a frame at once.

## Single windows

With feature bit 512 (and bit 2) a client can have niri windows streamed on their own, each
as a video stream of its own, captured by the compositor wherever the window is: on screen,
scrolled off niri's strip, or on another workspace of the output.

`WindowOpen { window }` asks for niri window `window` (its id in niri's IPC). The server
answers `WindowStream { stream, window, open: true }` once niri has started casting it, then
a `StreamStart` for `stream` (its size; `source` is 0, 0 and that size, the window's own
pixels) before the stream's first frame and again whenever its size changes (the window
resized, a popup opened beyond it), naming the first frame id of the new size. Stream ids
start at 2 and aren't used again within a session (frames of a closed stream may still be on
the way). Each window stream has its own frame ids, losses and `KeyframeRequest`s, as the
overview does; its frames carry no damage and are never refinements. A window already open
is answered with its stream again, and a keyframe.

`WindowStream { open: false, reason }` says a stream ended: closed by the client
(`WindowClose { stream }`), niri stopped casting it (the window closed), the server couldn't
open it (`stream` 0: no such window, at most 8 at once), or the session ended (not sent:
the connection is gone). A new session starts with no window streams; a client reconnecting
opens again the ones it shows.

How the server does it: niri implements `org.gnome.Mutter.ScreenCast` on the session bus
(what xdg-desktop-portal-gnome calls behind its dialog); the server is the desktop's user, so
it calls it itself, with no portal and no dialog: `CreateSession`, `RecordWindow
{window-id, cursor-mode: metadata (2)}`, `Start`, and the stream's `PipeWireStreamAdded` names a
PipeWire node. Its own PipeWire stream takes the node's buffers: niri's dmabufs, linear (the
modifier niri fixates from what both sides list), XRGB8888 or ARGB8888, at the window's size
with what niri draws around it (its shadow: foot's 1257 × 1368 window comes as 1267 × 1378),
which VAAPI imports as it does the output's captures; an encoder of its own per window
(the server's `--bitrate` and `--qp`, as the main stream starts), paced with the rest. niri
queues a buffer only when the window changed, at most as often as the output refreshes (and
the client's display, the stream's maximum frame rate). A window niri doesn't draw (another
workspace, scrolled off, the session locked) gets frame callbacks only about once a second
(niri 26.04 throttles invisible surfaces to 995 ms), so an application that repaints
continuously repaints, and is cast, once a second until it is shown again. The cast is
stopped (`Session.Stop`) whenever its stream ends; a server killed mid-cast leaves niri an
inactive cast until niri restarts (niri drops casts with their D-Bus objects, not with the
caller's connection).

**The pointer onto a window** (feature bit 1024). The client sends the pointer over a window's
picture as `WindowPointer { stream, x, y }`, a point of that stream's picture; `Button`s and
`Scroll`s after it happen there, until a `PointerMotion` goes back to desktop coordinates.
The server finds where niri shows the window, which niri's IPC says only for floating windows
(26.04's `tile_pos_in_workspace_view` is null for tiled ones; the view's scroll and the bars'
room decide where they are). The window's cast does say it: it is made with `cursor-mode`
metadata (2), so every buffer carries an `SPA_META_Cursor`, the pointer's position in the
window's picture while the pointer is over the window (niri sends a 1 × 1 transparent bitmap,
position 0, 0, when it leaves or hides), and niri queues a buffer whenever that changes. The
server put the pointer where it is, so the picture starts at (where it put the pointer) −
(the metadata's position). The consumer announces `SPA_PARAM_Meta` for the cursor (sizes up
to a 1024 × 1024 bitmap; niri's is 384 × 384) and reads every buffer's, encoded or not.

- A window's place is *sure* when a buffer agreed with where the pointer was put since niri
  last said anything that may move windows (`WindowLayoutsChanged`, `WindowFocusChanged`,
  workspace changes, a window opening or closing or changing its layout; a title changing
  doesn't). Then a `WindowPointer` is one pointer move, at once.
- Otherwise, and before every press and scroll unless the newest buffer, after the last move,
  already has the pointer on that point: the server *places* it. It puts the pointer where
  the window was (or, not known, at points it probably covers: a floating window's middle,
  else the middle of the window's tile height in its column across the output, a bit closer
  than the window is wide, the output's middle first), waits for the next buffer (60 ms; none
  comes if the pointer went from off the window to off it), and moves again by what the
  metadata says until the metadata says the pointer is on the point asked for. Before a press
  or scroll, a window not found on screen (its workspace not shown, or nowhere the guesses
  went) is focused (niri's `FocusWindow`, which brings it on screen), and once niri has been
  asked to move it, a place found is checked again a buffer later (it may still be sliding).
  At most 1.5 s for a press, 0.4 s for a hover; a press that can't be placed is left out, and
  its release. A hover that can't find the window doesn't look again until niri's next event.
- The output's transform: niri maps an output-bound absolute pointer (the virtual pointer)
  through it, so the server injects the panel's point for the screen point it wants.

Each look moves the desktop's pointer; with niri's focus following the pointer, a look that
passed over other windows ends with `FocusWindow` on this one. A pointer moving over a cast
window makes the cast queue buffers (the cursor changed) even if the window didn't change:
each is encoded like any other (a P frame with nothing new is small). Needs PipeWire ≥ 1.4.8
on the desktop (niri casts the cursor embedded otherwise; the server says so).

## Video datagrams

An encoded frame (an Annex-B access unit: for HEVC, VPS/SPS/PPS before every keyframe) is cut
into fragments that each fit one datagram. Every fragment carries the 24-byte header:

| Bytes | Field |
|---|---|
| 0 | kind = 0 (video) |
| 1 | flags: bit 0 keyframe, bit 1 refinement (the previous picture encoded again to sharpen it; not a new capture), bit 2 damage (the frame's data starts with its damage: lossless tiles, below), bit 3 strip (then, after the damage if any: u8 gesture, f32 total; strip drags, below); bits 4–7: with loss repair, a parity datagram follows every this many fragments (0: none) |
| 2–3 | u16 stream (0: the main picture; 1: the overview; 2 and up: single windows) |
| 4–7 | u32 frame id, +1 per frame per stream, wrapping |
| 8–9 | u16 fragment index |
| 10–11 | u16 fragment count |
| 12–19 | u64 capture_us: when the compositor presented the frame (server clock) |
| 20–23 | u32 server_us: capture to sent, on the server |

then that fragment's bytes. Fragments are as large as the path allows (QUIC's
`max_datagram_size`, about 1200 bytes through a Tailscale tunnel).

Loss: the client decodes frames strictly in order; a frame missing pieces holds the ones
after it. With loss repair (feature bit 2048, below) the missing pieces are asked for and
sent again, or rebuilt from parity. A frame still missing pieces when nothing of it has come
for twice the round trip plus 60 ms is lost: the client drops everything up to the next
keyframe and sends `KeyframeRequest`. (Reference-frame invalidation instead of the keyframe
needs an encoder of our own: ROADMAP, phase 6.)

Frames are damage-driven: the server sends one only when the screen changed, at most
`max_fps` a second (the server's `--fps`, 120 by default, lowered to the client's
`refresh_hz` and to the output's own refresh rate), so a still desktop costs nothing but keep-alives. Keyframes come only
when the client asks: `KeyframeRequest` is on the reliable control stream, and a client with
nothing decodable asks again every couple of seconds. (`--gop N` on the server adds a
keyframe every N frames as well; each is a whole picture, so the default is none.)

## Loss repair

With feature bit 2048 lost video datagrams are repaired, as WebRTC does, by what the round
trip allows (`crates/proto/src/repair.rs`; the receiving side is the shared `Reassembler`):

- **Asking again (NACK).** The client looks for what is missing: fragments behind one that
  came, a frame's tail once a later frame came or it has been silent 20 ms, and frames of
  which nothing came, between the last one decoded and the newest heard of. It sends their
  numbers in a datagram of kind 3: then, to the end, per frame `u16 stream, u32 frame, u16 n,
  n × u16 fragment index` (n 0: the whole frame, its count unknown). It asks again when a
  round trip and a half plus 10 ms pass without them, three times at most, and never while
  waiting for a keyframe. The server keeps every video datagram it sent for a second (16 MB at
  most) and sends those asked for again as they were, ahead of everything waiting to go. So
  that a frame lost whole is noticed when nothing comes after it, the server sends the last
  datagram of a burst once more 30 ms after it if nothing followed.
- **Parity (FEC).** While QUIC sees packets lost, frames of one fragment (typing's echo,
  whose loss a resend repairs only once it is noticed) get parity, and when the round trip is
  long (20 ms or more by default) every frame does: a parity datagram (kind 1) follows every k
  fragments of a frame (and its last, shorter group), padded to the largest datagram (QUIC
  would otherwise put a short frame and its parity in one packet, lost together): the frame's 24-byte header with byte 0 = 1, index = the group's first
  fragment and the flags' bits 4–7 = k, then `u16` the XOR of the group's payload lengths,
  then the XOR of the payloads (each padded with zeros to the longest). The fragments of such
  a frame say k in the same bits and leave two bytes of room, so the parity datagram fits
  too. One fragment lost in a group is rebuilt on arrival, without the round trip; what
  parity can't rebuild is asked for as above, once the group's parity came or should have.
  k is 10 under 2% loss, 5 under 6%, 3 above (QUIC's lost packets over those sent, each
  second, smoothed).

Keyframes go on reliable streams and need neither.

## Lossless tiles

Video blurs text a little, and keeps spending bits on a picture that doesn't change. When
both sides set feature bit 8, the server also sends the desktop's exact pixels where it has
been still, and the client draws them over the video: text that stays put is pixel-exact, and
costs nothing more once it is there.

**Damage.** Every main-stream frame (stream 0) then has flag bit 2 set, and its data starts
with what changed on the desktop since the frame before: `u16 count`, then count rectangles
`u16 x, y, w, h` in desktop pixels; count `0xFFFF` means all of it (and has no rectangles).
The coded picture follows. A refinement (the same picture again) has count 0. The server
takes the rectangles from the compositor (wlr-screencopy's `damage` events); a copy that
says nothing (a plain copy: the first frame, a keyframe request's) is all of it.

**Tiles.** The desktop is cut into 64×64 tiles (the last column and row smaller). A tile
that has been still for 150 ms and is inside the viewport goes to the client, read from the
last capture (at most a pass every 100 ms). They come on one stream (kind 5), opened by the
server, as `Tiles` messages: `frame`, the id of the main-stream frame whose picture they are
from; `raw_len`; and compressed data. The data of all the messages on the stream is one zstd
stream, flushed at the end of each message (a window of 16 MiB: a glyph or a line seen
before costs a few bytes the next time), so a message decompresses, with what came before
it, to exactly `raw_len` bytes: tiles one after another, each

| Bytes | Field |
|---|---|
| 2 | u16 column |
| 2 | u16 row |
| 1 | encoding: 0 raw, 1 palette |
| … | raw: w × h pixels, 4 bytes each (B, G, R, unused). Palette: u8 colours − 1, the colours (4 bytes each, as raw), then w × h bytes, an index each |

with pixels row by row and w × h the tile's size. The server uses a palette for tiles of at
most 256 colours (terminals, most text), raw otherwise.

**The rule.** A tile from frame T is shown until a frame after T damages it. Frames arrive as
datagrams and tiles on a reliable stream, so either may come first: the client remembers each
tile's frame, and for each tile position the last frame that damaged it, and takes a tile
only if nothing after its frame damaged it already. When a frame is lost, its damage is lost
with it: on asking for a keyframe the client forgets every tile, and takes tiles again from
the first keyframe newer than the last frame it had; the server, when it makes the keyframe
it was asked for, sends every tile again (tagged with that keyframe or later).

The client keeps the tiles in a desktop-sized texture with a mask of which are shown, and
draws them over each video picture (and at once when they come). With tiles on, the server
sends no refinements (the tiles are the sharper picture).

**Scrolling** (feature bit 32, with bit 8). When a terminal or an editor scrolls, every tile
of it is damaged, and its text would be video until it went still again. Instead the server
says how the pixels the client has moved: a `TileCopy` on the tiles stream, in order with
the tiles. The client moves the texture's rows `x, y, w, h` to start at row `dst_y` (same
columns), hides the tiles shown where they landed that aren't listed, and shows the listed
ones as tiles of frame `frame` would be (the rule above: unless a frame after it damaged
them). For that the client writes every tile it receives into the texture, and every move,
in the order they come, whether it shows them or not (while forgetting tiles after a loss
too; a move then shows nothing): the server keeps a copy of the texture so. On a frame whose
largest damaged rectangle is at least 256×128, with a quarter of its tiles at the client, the
server reads that region of the capture, finds the shift by matching row hashes against its
copy (rows seen more than twice, blank lines, don't vote; half of the rows that vote, and at
least 8, must agree), and lists the tiles wholly where the pixels land, taking them only from
tiles the client has and equal to the new picture pixel for pixel. Only what scrolled in waits
to go still. With no shift, a `TileCopy` with `dst_y` equal to `y` (a move of nothing) lists
the tiles damaged that didn't change, which stay shown: a window repainting all of itself,
blank lines scrolling.

**The picture cache** (feature bit 64, with bits 8, 32 and 2). Each side keeps, per niri
workspace left, a copy of its tile texture (and the client, which tiles it showed). When
niri makes another workspace active on the captured output (its event stream), the server
sends `TileStash { save, load, hold }` on the tiles stream, in order with the rest: both put
the texture away under `save` and, if `load` was put away, copy it back into the texture.
Nothing stays shown; with `hold` (`load` was there), the client shows at once the tiles
`load` showed when it was left, over whatever the video shows (niri's animation), and no
frame's damage hides them. When frames stop changing most of the screen for 80 ms (the
animation is over; at most 1.5 s), the server compares the capture with its copy and sends
`TileSettle { frame, keep }`: the held tiles go, but for `keep`, shown as of `frame` as
kept tiles are (unless a later frame damaged them). Which workspaces are kept is the same on
both sides without saying so: the newest put away, at most `max_for(width, height)` of them
(as many desktop-sized copies as fit in 128 MB, 1 to 8: 4 at 5120×1440), the oldest going
first (`glidecast_proto::stash`). The server's copy of the client's texture is trusted per
tile: where a batch of tiles written into it couldn't be sent, it isn't, and a settle never
keeps such a tile.

## Strip drags

With feature bit 256 (and bit 2: niri through the server) a sideways swipe on the client,
fitted, drags niri's strip the way niri's own Mod + middle-button drag does. The client sends
`StripDrag { gesture, end, total }` input events: a gesture number not seen before starts a
drag, `total` is how far it has moved so far in desktop pixels (positive: the picture moves
right, showing what lies to the left), and `end` lets go. Every event carries the whole total,
so one lost costs nothing once the next arrives. The server holds Super (unless the client
already does) and the middle button with the pointer in the middle of the output, moves the
pointer by the difference each time (relative motion: niri wraps the pointer around the output
during the drag, so it goes past the edges), and on `end` lets go of both and puts the pointer
back; niri then settles on a column. It notes when each movement went to the compositor.

Each main-stream frame drawn during a drag, and for a second after it ends, has flag bit 3:
its data says how much of the drag its picture shows, `gesture` and `total` as of one
refresh of the output before the picture was presented (a compositor draws a frame after one
vblank for the next). The client draws its picture shifted by what it has sent and the picture
doesn't show yet, so the strip follows the fingers at once; each picture takes over more of
the way, and the shift is gone once a picture shows the whole drag. niri's Mod has to come from
a real keyboard: on a physical output the server's uinput keyboard (Input, above).

## The clipboard

With feature bit 16 both sides carry copies over the connection: text (UTF-8) and PNG
images, each a `Clipboard` message on a clipboard stream (kind 8) opened by whichever side
copies first, one each way per connection. Messages there may be up to 32 MiB (not 1 MiB).

The server reaches the desktop's clipboard through wlr-data-control (niri, sway, Hyprland),
on the compositor it captures. Since that is the user's own clipboard:

- it sets the desktop's selection only with what the client sent, that is, only when
  something is copied on the client while it is connected;
- it reads the desktop's selection, and sends it, only when it changes while a client is
  connected, or within 60 s of the last one leaving (then the next client gets it: a copy
  made during a reconnect isn't lost). What was copied before a client connected isn't sent;
- neither side sends back what it was just given: each remembers the last value either way
  (as clipsync does), and the server doesn't read its own selection back.

The client (macOS) polls the general pasteboard's change count every 250 ms while
connected, sends a new copy (text, else a PNG), and sets the pasteboard with what the
server sends. A copy made while the connection was down goes once it is back; what was on
the pasteboard when the client started stays there. `GLIDECAST_CLIPBOARD=0` (either side)
turns it off. Other clients don't offer the feature yet.

Next to clipsync (one TCP connection per copy over Tailscale) both may deliver the same
copy: each side compares content and takes the second delivery as nothing new, so the
two coexist; glidecast's copy survives a relayed or flaky path (QUIC, reliable stream) and
reconnects, which is what loses clipsync's.

## Notifications

With feature bit 128 the server sends what applications on the desktop post as
notifications, so the client can show them as its own (the Mac's), seen with the viewer
hidden. The desktop keeps its notification daemon (swaync, mako, …): the server only
watches. A connection of its own to the session bus becomes a monitor
(`org.freedesktop.DBus.Monitoring.BecomeMonitor`, the session bus allows it to its own
user, as for `dbus-monitor`) for method calls `org.freedesktop.Notifications.Notify`, and
each becomes a `Notification` on a stream (kind 9) the server opens with the first:

- app name, summary and body, the body's markup (`<b>`, `<a href>`, entities) taken out
  and cut at 1000 characters; urgency from the `urgency` hint (normal without it); an icon
  only if it is a PNG file (the `image-path` hint or `app_icon` as a path, at most
  256 KiB), as theme icon names mean nothing on the client;
- `window`: the niri window of the process that sent it (the `sender-pid` hint, else the
  bus's `GetConnectionUnixProcessID` on a second connection), or of its nearest ancestor
  with a window; a process inside tmux descends from the tmux server, so then the window of
  a tmux client attached to the pane's session. A sender gone before it is looked at
  (notify-send exits once answered) has none;
- not those of glidecast's own process or with an app name starting with "glidecast";
- bursts coalesced: at most 3 in any 9 s; meanwhile the newest is held, and goes when its
  turn comes with "(+N more)" appended to its body;
- like the clipboard, one watcher for the server's process, from the first client that asks;
  notifications while no client is connected are kept for 60 s (at most 8) and go to the
  next one.

The Mac client shows each with UNUserNotificationCenter when it runs as Glidecast.app (a
bundle; macOS asks once to allow them) and with `osascript`'s `display notification` as a
plain binary; not at all while its window is the focused one (the user is looking at the
desktop). Low urgency is passive, normal and critical make a sound. A click brings the
viewer to the front and asks niri to focus `window` and centre its column. Replacing or
closing a notification (`replaces_id`, `CloseNotification`) isn't followed.
`GLIDECAST_NOTIFY=0` turns it off (either side).

## niri through the server

A bar click used to be `ssh desktop niri msg action …`: a remote command through the ssh
multiplexer, ~150 ms at a 36–75 ms round trip before niri acted. When both sides set feature
bit 2, the server speaks niri's IPC socket itself (JSON lines, no process) and:

- answers each `NiriRequest` with a `NiriReply` on the control stream, in order. Requests
  are what niri's socket takes (`"Version"`, `{"Action":{"FocusWindow":{"id":7}}}`), and
  only some: the read-only queries (`Version`, `Outputs`, `Workspaces`, `Windows`,
  `FocusedOutput`, `FocusedWindow`) and actions that move the focus or the view
  (`FocusWindow`, `FocusWorkspace`, `FocusWorkspaceUp`/`Down`, `FocusColumnLeft`/`Right`,
  `CenterColumn`, `CenterWindow`). Anything else, and any action from a `--view-only`
  server, is answered `{"Err":"not allowed by glidecast-server"}` without reaching niri.
- opens a window-manager stream (kind 6) and sends niri's event stream on it, a
  `NiriEvent` per line, from the full state niri starts with.

The socket is `$NIRI_SOCKET` or `$XDG_RUNTIME_DIR/niri.$WAYLAND_DISPLAY.*.sock`, and only one
named after the `WAYLAND_DISPLAY` the server captures: a server on another compositor
(a test sway) never reaches the niri of the session next to it. Without the feature (VNC,
an older server, `GLIDECAST_NIRI_SSH=1`) the client goes over ssh as before.

## Input datagrams

On the input stream one lost packet holds back every key behind it until QUIC resends it
(a round trip or more). So when both sides agree (`features` bit 1), the client sends input
as datagrams instead; the input stream is still opened, and used when a datagram can't be
(the path allows none).

| Bytes | Field |
|---|---|
| 0 | kind = 2 (input) |
| 1–4 | u32 sequence number of the first event in this datagram |
| 5– | events, oldest first, each framed as on a stream (u32 length, u8 type, body; types 64–67) |

Every event gets the next sequence number (from 0, wrapping). Each datagram carries the
newest events that fit, up to 16, so a lost datagram's events come again in the next; when
more than 16 events are queued at once, a datagram goes out after every 16, so none falls
out of the window unsent. Only input goes in these datagrams: control messages (a
viewport, a request to niri) go on the control stream even when queued between input
events. (A server takes a viewport found in an input datagram, as clients up to 412289d
sent them there.) After
the last event of a burst the same datagram is sent again 5, 20, 60, 150, 400 and 1000 ms
later, so losing the last one (a key's release) costs milliseconds, and a link that drops
out for up to a second still delivers it, not a stuck key. The server applies
events in sequence order, each once: those numbered at or after the next it expects
(wrapping comparison), skipping repeats and late arrivals. Events older than the 16 a
datagram can hold, all of whose datagrams were lost, are gone; the server counts them.

**Held keys.** The compositor repeats a key for as long as it is down, so the server never
leaves one down for a client that is gone: when a session ends (closed, timed out, replaced
by a reconnecting client) it releases every key and button it pressed, and while keys are
held it lets go of them if nothing at all (pings come every 500 ms) has come from the client
for 1.2 s. A busy compositor (its socket full, EAGAIN) is waited for: what it hasn't read yet
stays buffered rather than ending input (`scripts/test-input.sh`).

## Clock offset and latency

`Ping` carries the client's send time; `Pong` echoes it with the server's time. With the
return time, `offset = server_us − (sent + rtt/2)`; the client keeps the last 16 samples and
uses the one with the smallest round trip (the least queueing). Capture-to-present latency
is then `present_client_us + offset − capture_us`. Over Tailscale on a LAN the offset is
good to a fraction of a millisecond, which is below what the overlay shows.

## Versioning

`VERSION` (now 1) goes up on any incompatible change; client and server must match, and the
server answers a mismatch with `Error`. ALPN carries the major version too, so a v2 server
can serve both.
