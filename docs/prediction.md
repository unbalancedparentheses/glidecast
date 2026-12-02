# Typing prediction: where the cursor is

Phase 7's first step is mosh's local echo: a printable key typed into a terminal at a prompt
or in an editor is drawn at the remote cursor at once, faint or underlined until the real
picture shows it, and dropped then. mosh can do it because it runs the terminal emulator on
both ends: it knows the cursor cell and the font. glidecast sees pixels. This note is about
what can tell the client where the cursor is and how big a cell is, robustly, and what that
leaves to build.

**Status:** implemented in the client (`crates/client/src/predict.rs`, the state machine,
unit-tested; drawn by `Bar::guesses` through the renderer's prediction layer), on by default,
`GLIDECAST_PREDICT=0` turns it off. Guesses are drawn in a local font, light grey and
underlined, centred in the learned cell: the glyph cache from lossless tiles (below) is not
done yet (the client keeps no CPU copy of the tiles), nor colours taken from the terminal.
`--bench` reports "key to guess drawn" and how many guesses were confirmed or wrong; use
letters (GLIDECAST_BENCH_KEYS=61,62,63,…), since BackSpace disarms.

**Measured** (2026-12-02, `scripts/bench.sh 40` with `KEYS=61,…,68`, headless sway and foot
over Tailscale's direct path): 38 of 40 keys guessed (the first two arm it), 38 confirmed, 0
wrong. The first measurement found 0 guesses drawn for 38 confirmed: a guess waited for the
next redraw, which was the echo's own picture, so it was never seen. Now a key that makes a
guess asks for a redraw at once, and a guess whose echo doesn't come within 400 ms is erased
by a timer, not by the next picture. Key to guess drawn: 0.1 ms p50 (the frame with it is
submitted; it reaches the panel at the next refresh, ≤ 8.3 ms at 120 Hz, not timed
separately), against 25 ms key to screen for the desktop's own picture of it (28 ms with
`GLIDECAST_PREDICT=0`: the same, within the noise of the path). Not measured: over a long
path (where it matters), and on the live niri session.

The glyphs from the tiles are not cheap as things are: the client keeps no CPU copy of what
its tile texture holds (tiles go straight to the GPU, and scroll moves happen there), so it
would need that copy (the whole desktop, 29 MB at 5120×1440, kept in step with every tile
and move, as the server's mirror is) or a read-back from the GPU, then a cache from
character to cell pixels filled 150 ms after each confirmed echo. Left for later.

## Candidates

**1. The text-input protocol (`zwp_text_input_v3`).** Applications that take text tell the
compositor their cursor rectangle (`set_cursor_rectangle`), for input methods to place their
candidate windows; foot sends the cursor cell, GTK and Qt the caret. niri implements text
input and input methods (smithay's `TextInputManagerState`, `InputMethodManagerState`). But
the rectangle reaches only an input method (`zwp_input_method_v2`), and only as
`zwp_input_popup_surface_v2.text_input_rectangle`, in the coordinates of the popup that the
compositor places next to it: an input method is never told where on the output that is.
And there is one input method per seat: glidecast taking that role would push out the user's
own (fcitx5) and change how every text field behaves. Rejected: it gives a position only
relative to a surface we can't place, at the price of the user's IME.

**2. Per-terminal integration.** foot, kitty and wezterm can report the cursor (escape
sequences answered to the application, kitty's remote control), but only to programs running
inside them, not to a viewer outside; and a shell hook (OSC 133 prompts, OSC 7) reaches the
terminal, not us. It would mean one integration per terminal, inside the user's shell
config. Rejected as the base; maybe later as a precision boost.

**3. Accessibility (AT-SPI).** GTK and Qt export caret positions to AT-SPI; terminals mostly
don't (foot doesn't implement it), and positions there are window-relative with no window
origin on Wayland. Rejected.

**4. The picture itself: learn from the echoes (chosen).** The server already sends, with
every frame, what changed (damage rectangles, `feature::LOSSLESS`), and the client already
has pixel-exact tiles of still regions. When a printable key goes out at time t and the next
frame that changed anything changes only a small area (a cell or two: the glyph, the old and
new cursor), that area is the echo: it says where the cursor was (the glyph's cell), where it
is now (the cell to its right), and the cell's size. Two echoes in a row on one line, one cell
apart, confirm the cell width; the cell height is the damage's height. No protocol, no
compositor or terminal support, and it works the same in foot, kitty, a browser's text
field (where it simply never gets two confirmations in a row and stays off).

## The rules (mosh's, on pixels)

- **Arm** only after two consecutive printable keys each confirmed by an echo of one cell,
  the second exactly one cell right of the first, in the same row. Then the prediction for the
  next key is the cell right of the last echo.
- **Predict** a printable key (no Ctrl, Alt or Super; not Enter, Tab, arrows, BackSpace) while
  armed: draw it at once in the predicted cell, faint, underlined.
- **Confirm** when a frame's damage covers the predicted cell (and little else): drop the
  drawing (the real glyph is in the video, then in the tiles), and move the prediction one cell.
- **Disarm** on anything else: a non-printable key, a frame with damage elsewhere or larger
  than a few cells (output, a redraw, a scroll), a prediction unconfirmed after a timeout
  (RTT + 100 ms: a password prompt, an editor in normal mode), the pointer clicking, the
  viewport changing, a lost frame. Everything predicted is erased; arming starts over.
- **Several in flight**: keys typed before the echoes come are predicted one cell apart,
  each confirmed in order; the first one that fails disarms and erases them all.

## The glyphs

A predicted character should look like the terminal's. The client can do better than a
local font: every confirmed echo's cell is, once still, a lossless tile (exact pixels); a
cache of (character → cell pixels, with the colours of that line) lets the next `e` be drawn
with the very pixels the terminal drew. A character not seen yet is drawn with cosmic-text
(the bar's font machinery) in a monospace face scaled to the cell height, faint: it is
replaced within a round trip anyway.

## What it needs

- Client: the damage of each frame in order with the keys sent (the network thread has
  both; the frame's `server_us`/`capture_us` against the key's send time places the echo
  after the key), a predictor state machine (`predict.rs`: armed/disarmed, cells, the
  pending list, the glyph cache), and an overlay pass in the renderer (a small texture per
  predicted cell, drawn after the tiles).
- Server: nothing new. Damage must be precise, which it is on sway and niri (wlr-screencopy
  damage), and per frame (tiles on).
- Tests: the predictor as a pure state machine fed (key, damage) sequences recorded from the
  headless sway (`bench-server.sh` with VERBOSE prints damage), so every rule above is a unit
  test; then bench.sh with a delay (GLIDECAST_LOSS-style added latency) for key-to-glyph.

## Expected effect

Key to glyph drops from a round trip plus encode and decode (~15 ms on the LAN, the RTT plus
that away from home) to one frame of the client (~8 ms at 120 Hz), for steady typing in a
terminal; the first two keys of a word after any other action still wait for the echo.
