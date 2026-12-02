#!/usr/bin/env bash
# The picture cache per niri workspace (feature::STASH), on the desktop with no window and no
# network: a throwaway niri, nested in a throwaway headless sway (nothing reaches the real
# session), a terminal of different text on each of its workspaces, glidecast-server on
# loopback and glidecast-probe watching with lossless tiles, while workspaces are switched
# back and forth through the nested niri's own socket (niri's animations on, slowdown 0.8,
# as the real desktop). It prints, for each switch, the time from niri's action to the
# picture shown from the cache (the probe's TileStash) and to the switch settling
# (TileSettle), the tile bytes, and at the end the tiles against a screenshot.
#
#   scripts/bench-stash.sh [N]          N switches (default 12), 1.5 s apart (GAP=1500)
#   STASH=0 scripts/bench-stash.sh      without the cache, to compare
#   REV=2cb2e76 scripts/bench-stash.sh  an older server (from GitHub)
#
# The probe, and unless REV says otherwise the server, are built from this working tree.
set -euo pipefail

N=${1:-12}
DESKTOP=${DESKTOP:-desktop}
rsync -a --delete --exclude target --exclude result --exclude .git \
  "$(git rev-parse --show-toplevel)/" "$DESKTOP:.cache/glidecast-bench-src/"
FLAKE=path:.cache/glidecast-bench-src
SERVER=$FLAKE
[ -n "${REV:-}" ] && SERVER=github:unbalancedparentheses/glidecast/$REV

ssh "$DESKTOP" N="$N" FLAKE="$FLAKE" SERVER="$SERVER" GAP="${GAP:-1500}" STASH="${STASH:-}" \
  VERBOSE="${VERBOSE:-}" bash -s <<'REMOTE'
set -e
FLAKE=path:$HOME/${FLAKE#path:}
case $SERVER in path:*) SERVER=$FLAKE ;; esac
dir=~/.cache/glidecast-bench-stash; mkdir -p "$dir"; cd "$dir"
stop() {
  pkill -f '[g]lidecast-bench-stash/server/bin/glidecast-server' || true
  pkill -f '[g]lidecast-bench-stash/niri.kdl' || true
  pkill -f '[g]lidecast-bench-stash/sway.config' || true
}
trap stop EXIT
export XDG_RUNTIME_DIR=/run/user/$(id -u) XDG_CONFIG_HOME=$dir
nix build -o server "$SERVER#server" 2>/dev/null
nix build -o probe "$FLAKE#server" 2>/dev/null
nix build -o sway nixpkgs#sway 2>/dev/null
nix build -o niri nixpkgs#niri 2>/dev/null
nix build -o foot nixpkgs#foot 2>/dev/null
nix build -o grim nixpkgs#grim 2>/dev/null
nix build -o py nixpkgs#python3 2>/dev/null
cat > sway.config <<C
output HEADLESS-1 resolution 1920x1080 bg #202830 solid_color
default_border none
C
# Two workspaces of text: a terminal on each (opened on the first, moved down).
text() { echo "seq -f '$1 %03g the quick brown fox jumps over the lazy dog; pack my box with five dozen liquor jugs' 1 80; exec cat"; }
cat > niri.kdl <<C
hotkey-overlay { skip-at-startup; }
animations { slowdown 0.8; }
prefer-no-csd
layout { gaps 0; focus-ring { off; }; border { off; }; default-column-width { proportion 1.0; }; }
spawn-at-startup "$dir/foot/bin/foot" "-o" "font=monospace:size=12" "sh" "-c" "$(text one)"
C
gpu=$(ls /dev/dri/renderD* | head -1)
before=$(ls "$XDG_RUNTIME_DIR" | grep -E '^wayland-[0-9]+$' || true)
WLR_BACKENDS=headless WLR_LIBINPUT_NO_DEVICES=1 WLR_RENDER_DRM_DEVICE=$gpu WAYLAND_DISPLAY= \
  SWAYSOCK=$XDG_RUNTIME_DIR/glidecast-bench-stash-sway.sock \
  nohup timeout 300 "$dir/sway/bin/sway" -c "$dir/sway.config" > sway.log 2>&1 < /dev/null &
# The display a compositor started since $before made (waits for it, up to 20 s).
appeared() {
  for _ in $(seq 1 40); do
    d=$(comm -13 <(echo "$before") <(ls "$XDG_RUNTIME_DIR" | grep -E '^wayland-[0-9]+$') | head -1)
    [ -n "$d" ] && { echo "$d"; return; }
    sleep 0.5
  done
  echo "no new Wayland display" >&2; exit 1
}
sw=$(appeared)
before=$(ls "$XDG_RUNTIME_DIR" | grep -E '^wayland-[0-9]+$' || true)
rm -f niri.log
WAYLAND_DISPLAY=$sw NIRI_SOCKET= nohup timeout 290 "$dir/niri/bin/niri" -c "$dir/niri.kdl" \
  > niri.log 2>&1 < /dev/null &
# niri says which display it made (a stale socket of an earlier one may share the name).
for _ in $(seq 1 40); do
  nd=$(grep -oE 'listening on Wayland socket: wayland-[0-9]+' niri.log | grep -oE 'wayland-[0-9]+$' || true)
  [ -n "$nd" ] && break
  sleep 0.5
done
export WAYLAND_DISPLAY=$nd
sleep 2
export NIRI_SOCKET=$(ls "$XDG_RUNTIME_DIR"/niri."$WAYLAND_DISPLAY".*.sock | head -1)
niri() { "$dir/niri/bin/niri" msg "$@"; }
niri action focus-workspace 2 >/dev/null
niri action spawn -- "$dir/foot/bin/foot" -o font=monospace:size=12 sh -c "$(text two)" >/dev/null
sleep 2
niri action focus-workspace 1 >/dev/null
sleep 1
"$dir/server/bin/glidecast-server" allow "$("$dir/probe/bin/glidecast-probe" --fingerprint-self)" bench >/dev/null
fp=$("$dir/server/bin/glidecast-server" fingerprint)
[ -n "$VERBOSE" ] && export GLIDECAST_VERBOSE=1
nohup timeout 280 "$dir/server/bin/glidecast-server" --listen 127.0.0.1:7425 \
  > server.log 2>&1 < /dev/null &
sleep 2
[ -n "$STASH" ] && export GLIDECAST_STASH=$STASH
secs=$(( N * GAP / 1000 + 6 ))
GLIDECAST_PROBE_LOSSLESS=1 GLIDECAST_PROBE_TILES=$dir/tiles.ppm GLIDECAST_FINGERPRINT=$fp \
  timeout 200 "$dir/probe/bin/glidecast-probe" 127.0.0.1:7425 "$secs" > probe.out 2> probe.log &
probe=$!
sleep 3
: > actions
for i in $(seq 1 "$N"); do
  echo "$(date +%s%3N) $(( i % 2 == 1 ? 2 : 1 ))" >> actions
  niri action focus-workspace $(( i % 2 == 1 ? 2 : 1 )) >/dev/null
  sleep "$(awk "BEGIN { print $GAP / 1000 }")"
done
wait $probe || true
grep -E "^tiles|^stash|^frames" probe.out || true
"$dir/py/bin/python3" - actions probe.log <<'PY'
import re, sys
acts = [int(l.split()[0]) for l in open(sys.argv[1])]
stash, settle = [], []
for l in open(sys.argv[2]):
    m = re.search(r'stash \d+ -> \d+ at (\d+) ms, (\d+) tiles', l)
    if m: stash.append((int(m.group(1)), int(m.group(2))))
    m = re.search(r'settled at (\d+) ms, (\d+) tiles', l)
    if m: settle.append((int(m.group(1)), int(m.group(2))))
def after(t, evs):
    later = [e for e in evs if e[0] >= t]
    return later[0] if later else None
shown, settled = [], []
for a in acts:
    s = after(a, stash); z = after(a, settle)
    if s and s[1] > 0: shown.append(s[0] - a)
    if z: settled.append(z[0] - a)
def p50(v): return sorted(v)[len(v) // 2] if v else None
print(f"switches: {len(acts)}; shown from the cache after {len(shown)}: action to cache shown p50 {p50(shown)} ms (max {max(shown) if shown else None}); action to settled p50 {p50(settled)} ms")
PY
# The tiles the probe has against a screenshot of the nested niri.
"$dir/grim/bin/grim" -t ppm shot.ppm
"$dir/py/bin/python3" - tiles.ppm shot.ppm <<'PY'
import sys
def ppm(p):
    b = open(p, 'rb').read()
    parts = b.split(maxsplit=4)
    return int(parts[1]), int(parts[2]), parts[4]
w, h, t = ppm(sys.argv[1]); w2, h2, s = ppm(sys.argv[2])
assert (w, h) == (w2, h2), ((w, h), (w2, h2))
# A nested niri's (winit) capture comes upside down (the server doesn't turn y-inverted
# buffers over): compare with the screenshot turned over too, and take the better.
flipped = b''.join(s[y * w * 3:(y + 1) * w * 3] for y in reversed(range(h)))
def compare(s):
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
    return same, differ
(same, differ), note = max((compare(s), ""), (compare(flipped), " (upside down)"))
print(f"tiles vs screenshot{note}: {same} tiles pixel-exact, {differ} differ")
PY
grep -E 'stash:|error|panic' server.log | tail -5 || true
REMOTE
