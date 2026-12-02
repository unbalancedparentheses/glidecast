#!/usr/bin/env bash
# The server's side alone, on the desktop, with no window anywhere and no network: a throwaway
# headless sway (foot running `cat`), glidecast-server on loopback, and glidecast-probe
# typing into it, each key timed to the next encoded frame received (docs/benchmark.md).
# That is input injection, the compositor, capture, encode and sending; what the server's
# changes move. Everything is stopped at the end (and bounded by timeouts anyway).
#
#   scripts/bench-server.sh [N]                 N keys (default 60): x and BackSpace by turns
#   FILL=1 KEYS=ff0d scripts/bench-server.sh    a screen of text, scrolled a line per Enter
#   REV=0911bf7 scripts/bench-server.sh         an older server (from GitHub), to compare
#   SERVER_ARGS="--fps 60" scripts/bench-server.sh
#   ENCODER_OPTS=max_frame_size=60000 ...      more ffmpeg encoder options (experiments)
#   LOSS=0.05 scripts/bench-server.sh          the probe loses 5% of the packets it sends
#   INPUT_STREAM=1 scripts/bench-server.sh      input on the reliable stream, not datagrams
#   VIEW=x,y,w,h,pw,ph scripts/bench-server.sh  ask for that viewport (phase 4)
#   CMD='...' scripts/bench-server.sh           what the terminal runs (default cat); e.g.
#                                               text scrolling all the time, for bitrates
#   GAP=125 scripts/bench-server.sh             the next key 125 ms after an answer (300)
#   OVERVIEW=1 scripts/bench-server.sh          take the overview stream too (phase 4)
#   ZOOMOUT=5,3376,950 VIEW=... scripts/bench-server.sh  5 s after VIEW, ask for the whole
#                                               desktop at 3376×950 and time its first picture
#   LOSSLESS=1 scripts/bench-server.sh          take lossless tiles (phase 5): their bytes, last
#                                               change -> tiles, and at the end the tiles
#                                               compared with a screenshot, pixel for pixel
#   LINGER=20000 N=0 scripts/bench-server.sh    20 s more after the last key (idle, or CMD's
#                                               output: bitrates)
#   ALPHA=0.88 BG=... scripts/bench-server.sh   a translucent terminal (the wallpaper shows
#                                               through: text scrolls over a picture that doesn't)
#   BG=~/Pictures/x.png scripts/bench-server.sh  that image as the wallpaper and the terminal a
#                                               1600x900 window over it (a desktop's mix)
#   SCROLL=0 LOSSLESS=1 scripts/bench-server.sh  tiles without scroll detection (to compare)
#   CAP=4000 scripts/bench-server.sh            the client caps the bitrate at 4 Mbit/s (data saver)
#   KEYFRAMES=5 scripts/bench-server.sh         ask for a keyframe every 5 s (their sizes)
#   PSNR=1 scripts/bench-server.sh              at the end, the last picture received (decoded)
#                                               against a screenshot: PSNR, for bitrates that
#                                               mean something (a still screen; no VIEW)
#
# The probe, and unless REV says otherwise the server, are built from this working tree,
# copied to the desktop. Environment: DESKTOP (ssh name, default desktop), SIZE (sway's
# output, default 1920x1080).
set -euo pipefail

N=${1:-60}
DESKTOP=${DESKTOP:-desktop}
rsync -a --delete --exclude target --exclude result --exclude .git \
  "$(git rev-parse --show-toplevel)/" "$DESKTOP:.cache/glidecast-bench-src/"
FLAKE=path:.cache/glidecast-bench-src
SERVER=$FLAKE
[ -n "${REV:-}" ] && SERVER=github:unbalancedparentheses/glidecast/$REV

ssh "$DESKTOP" N="$N" FILL="${FILL:-}" FLAKE="$FLAKE" SERVER="$SERVER" KEYS="${KEYS:-78,ff08}" \
  SIZE="${SIZE:-1920x1080}" GAP="${GAP:-300}" SERVER_ARGS="'${SERVER_ARGS:-}'" \
  GLIDECAST_ENCODER_OPTS="'${ENCODER_OPTS:-}'" LOSS="${LOSS:-0}" \
  INPUT_STREAM="${INPUT_STREAM:-}" VERBOSE="${VERBOSE:-}" LOSSLESS="${LOSSLESS:-}" LINGER="${LINGER:-}" VIEW="${VIEW:-}" OVERVIEW="${OVERVIEW:-}" ZOOMOUT="${ZOOMOUT:-}" BG="${BG:-}" CAP="${CAP:-}" SCROLL="${SCROLL:-}" KEYFRAMES="${KEYFRAMES:-}" PSNR="${PSNR:-}" ALPHA="${ALPHA:-1.0}" CMD="'${CMD:-cat}'" bash -s <<'REMOTE'
set -e
FLAKE=path:$HOME/${FLAKE#path:}
case $SERVER in path:*) SERVER=$FLAKE ;; esac
dir=~/.cache/glidecast-bench-server; mkdir -p "$dir"; cd "$dir"
stop() {
  pkill -f '[g]lidecast-bench-server/server/bin/glidecast-server' || true
  pkill -f '[g]lidecast-bench-server/sway.config' || true
}
trap stop EXIT
bg="#202830 solid_color"; float=
if [ -n "$BG" ]; then
  bg="$BG fill"
  float="for_window [app_id=foot] floating enable, resize set 1600 900, move position 200 200"
fi
cat > sway.config <<C
output HEADLESS-1 resolution $SIZE@144Hz bg $bg
default_border none
$float
exec foot -o font=monospace:size=14 -o colors.alpha=$ALPHA sh -c '$CMD'
C
export XDG_RUNTIME_DIR=/run/user/$(id -u) XDG_CONFIG_HOME=$dir GLIDECAST_ENCODER_OPTS
gpu=$(ls /dev/dri/renderD* | head -1)
nix build -o server "$SERVER#server" 2>/dev/null
nix build -o probe "$FLAKE#server" 2>/dev/null
nix build -o sway nixpkgs#sway 2>/dev/null
nix build -o swaybg nixpkgs#swaybg 2>/dev/null
nix build -o foot nixpkgs#foot 2>/dev/null
before=$(ls "$XDG_RUNTIME_DIR" | grep -E '^wayland-[0-9]+$' || true)
WLR_BACKENDS=headless WLR_LIBINPUT_NO_DEVICES=1 WLR_RENDER_DRM_DEVICE=$gpu WAYLAND_DISPLAY= \
  PATH=$dir/foot/bin:$dir/swaybg/bin:$PATH SWAYSOCK=$XDG_RUNTIME_DIR/glidecast-bench-server-sway.sock \
  nohup timeout 600 "$dir/sway/bin/sway" -c "$dir/sway.config" > sway.log 2>&1 < /dev/null &
sleep 3
export WAYLAND_DISPLAY=$(comm -13 <(echo "$before") <(ls "$XDG_RUNTIME_DIR" | grep -E '^wayland-[0-9]+$') | head -1)
"$dir/server/bin/glidecast-server" allow "$("$dir/probe/bin/glidecast-probe" --fingerprint-self)" bench >/dev/null
fp=$("$dir/server/bin/glidecast-server" fingerprint)
# shellcheck disable=SC2086
[ -n "$VERBOSE" ] && export GLIDECAST_VERBOSE=1
# Scroll detection is off in the server unless asked for (for now): on here unless SCROLL=0.
export GLIDECAST_SCROLL=${SCROLL:-1}
nohup timeout 590 "$dir/server/bin/glidecast-server" --listen 127.0.0.1:7422 $SERVER_ARGS \
  > server.log 2>&1 < /dev/null &
sleep 2
if [ -n "$FILL" ]; then
  text=$(for i in $(seq 1 70); do
    printf '%03d the quick brown fox jumps over the lazy dog; pack my box with five dozen liquor jugs\n' "$i"
  done)
  GLIDECAST_FINGERPRINT=$fp GLIDECAST_PROBE_TYPE="$text" timeout 60 \
    "$dir/probe/bin/glidecast-probe" 127.0.0.1:7422 8 >/dev/null 2>&1 || true
fi
[ -n "$INPUT_STREAM" ] && export GLIDECAST_INPUT_STREAM=1
[ -n "$OVERVIEW" ] && export GLIDECAST_PROBE_OVERVIEW=1
[ -n "$LOSSLESS" ] && export GLIDECAST_PROBE_LOSSLESS=1 GLIDECAST_PROBE_TILES=$dir/tiles.ppm
[ -n "$LINGER" ] && export GLIDECAST_PROBE_LINGER_MS=$LINGER
[ -n "$KEYFRAMES" ] && export GLIDECAST_PROBE_KEYFRAMES=$KEYFRAMES
[ -n "$CAP" ] && export GLIDECAST_PROBE_CAP=$CAP
[ -n "$SCROLL" ] && export GLIDECAST_SCROLL=$SCROLL
GLIDECAST_PROBE_ZOOMOUT=$ZOOMOUT GLIDECAST_PROBE_VIEW=$VIEW GLIDECAST_LOSS=$LOSS GLIDECAST_FINGERPRINT=$fp GLIDECAST_PROBE_KEYS=$N GLIDECAST_BENCH_KEYS=$KEYS GLIDECAST_PROBE_GAP_MS=$GAP timeout 300 \
  "$dir/probe/bin/glidecast-probe" 127.0.0.1:7422 280 "$dir/out.hevc" 2> probe.log | grep -E "^probe keys|^frames|^overview|^probe zoom|^tiles|^scroll"
echo "keyframes: $(grep -c '^probe: keyframe' probe.log) $(grep '^probe: keyframe' probe.log | tr '\n' ' ')"
grep -E 'encode_us' probe.log | tail -2 || true
grep -E 'input as|lost \(beyond|skipping|capturing|overview|tiles:' probe.log server.log | grep -v 'tiles: .* for frame' || true
grep -E 'encoding at' server.log | tail -3 || true
if [ -n "$PSNR" ]; then
  # The screen is still: its last picture decoded against a screenshot of it.
  nix build -o grim nixpkgs#grim 2>/dev/null
  nix build -o ffmpeg nixpkgs#ffmpeg.bin 2>/dev/null; ff=$dir/ffmpeg-bin/bin/ffmpeg
  "$dir/grim/bin/grim" -t ppm shot.ppm
  "$ff" -v error -y -i out.hevc -update 1 -pix_fmt rgb24 last.ppm
  "$ff" -v info -i last.ppm -i shot.ppm -lavfi psnr -f null - 2>&1 \
    | grep -o 'PSNR.*' || true
fi
if [ -n "$LOSSLESS" ] && [ -f tiles.ppm ]; then
  # The screen as it is now (still) against the tiles the probe ended with.
  nix build -o grim nixpkgs#grim 2>/dev/null
  nix build -o py nixpkgs#python3 2>/dev/null
  "$dir/grim/bin/grim" -t ppm shot.ppm
  "$dir/py/bin/python3" - tiles.ppm shot.ppm <<'PY'
import sys
def ppm(p):
    b = open(p, 'rb').read()
    parts = b.split(maxsplit=4)
    return int(parts[1]), int(parts[2]), parts[4]
w, h, t = ppm(sys.argv[1]); w2, h2, s = ppm(sys.argv[2])
assert (w, h) == (w2, h2), ((w, h), (w2, h2))
same = differ = 0
for ty in range(0, h, 64):
    for tx in range(0, w, 64):
        rows = [(y * w + tx) * 3 for y in range(ty, min(ty + 64, h))]
        n = min(64, w - tx) * 3
        a = b''.join(t[r:r + n] for r in rows)
        if not any(a):
            continue
        if a == b''.join(s[r:r + n] for r in rows):
            same += 1
        else:
            differ += 1
            sb = b''.join(s[r:r + n] for r in rows)
            bad = sum(1 for i in range(0, len(a), 3) if a[i:i+3] != sb[i:i+3])
            print(f"  tile at {tx},{ty}: {bad} pixels differ")
print(f"tiles vs screenshot: {same} tiles pixel-exact, {differ} differ")
PY
fi
REMOTE
