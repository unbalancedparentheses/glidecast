#!/usr/bin/env bash
# Sideways swipes along niri's strip through the real client (this Mac's glidecast as
# --bench: no focus taken), into a throwaway niri nested in a throwaway headless sway on the
# desktop (nothing reaches the live session): five terminals of different text, half a
# screen wide each, niri's Mod+Wheel bindings as on the desktop.
#
#   scripts/bench-strip.sh [N]        N swipes (default 8), back and forth: dragging the
#                                     strip (feature::STRIP), the picture drawn at once
#   STRIP=0 scripts/bench-strip.sh    without: a column per swipe (Mod + a sideways wheel
#                                     click, key f0000003), timed key to screen
#   DELAY=15 LOSS=1 ...               through a UDP relay on the desktop adding DELAY ms
#                                     each way (the round trip + 2*DELAY) and LOSS % loss
#
# The client prints, per swipe, the swipe to the picture moving here and to niri's own
# picture moving, how far ahead of niri's the drawn picture runs, and the lift to niri's
# picture showing all of it. GLIDECAST_BENCH_DRAG / _MS set the swipe (600 points, 400 ms).
set -euo pipefail
N=${1:-8}
DESKTOP=${DESKTOP:-desktop}
CLIENT=${CLIENT:-target/release/glidecast}
ADDR=${ADDR:-$(ssh "$DESKTOP" tailscale ip -4)}
PORT=7427
RELAY=7428
ME=$("$CLIENT" --fingerprint-self)
rsync -a --delete --exclude target --exclude result --exclude .git \
  "$(git rev-parse --show-toplevel)/" "$DESKTOP:.cache/glidecast-bench-src/"
remote() { ssh "$DESKTOP" ADDR="$ADDR" PORT=$PORT RELAY=$RELAY ME="$ME" DELAY="${DELAY:-}" LOSS="${LOSS:-0}" bash -s; }
stop() {
  remote <<'R' || true
pkill -f '[g]lidecast-bench-strip/server/bin/glidecast-server' || true
pkill -f '[g]lidecast-bench-strip/niri.kdl' || true
pkill -f '[g]lidecast-bench-strip/sway.config' || true
pkill -f '[u]dp-delay.py .*:7428' || true
pkill -f '[g]lidecast-probe 127.0.0.1:7429' || true
R
}
trap stop EXIT
FP=$(remote <<'R'
set -e
dir=~/.cache/glidecast-bench-strip; mkdir -p "$dir"; cd "$dir"
FLAKE=path:$HOME/.cache/glidecast-bench-src
export XDG_RUNTIME_DIR=/run/user/$(id -u) XDG_CONFIG_HOME=$dir
nix build -o server "$FLAKE#server" 2>/dev/null
for p in sway niri foot python3; do nix build -o $p nixpkgs#$p 2>/dev/null; done
cat > sway.config <<C
output HEADLESS-1 resolution 1920x1080@144Hz bg #202830 solid_color
default_border none
C
text() { echo "seq -f '$1 %03g the quick brown fox jumps over the lazy dog' 1 60; exec cat"; }
{
  echo 'hotkey-overlay { skip-at-startup; }'
  echo 'animations { slowdown 0.8; }'
  echo 'prefer-no-csd'
  echo 'input { mod-key "Super"; mod-key-nested "Super"; }'
  echo 'layout { gaps 12; default-column-width { proportion 0.5; }; }'
  for w in one two three four five; do
    echo "spawn-at-startup \"$dir/foot/bin/foot\" \"-o\" \"font=monospace:size=$((9 + ${#w}))\" \"sh\" \"-c\" \"$(text $w)\""
  done
  cat <<'B'
binds {
    Mod+WheelScrollDown { focus-column-right; }
    Mod+WheelScrollUp { focus-column-left; }
    Mod+WheelScrollRight { focus-column-right; }
    Mod+WheelScrollLeft { focus-column-left; }
}
B
} > niri.kdl
gpu=$(ls /dev/dri/renderD* | head -1)
appeared() {
  for _ in $(seq 1 40); do
    d=$(comm -13 <(echo "$before") <(ls "$XDG_RUNTIME_DIR" | grep -E '^wayland-[0-9]+$') | head -1)
    [ -n "$d" ] && { echo "$d"; return; }
    sleep 0.5
  done
  echo "no new Wayland display" >&2; exit 1
}
before=$(ls "$XDG_RUNTIME_DIR" | grep -E '^wayland-[0-9]+$' || true)
WLR_BACKENDS=headless WLR_LIBINPUT_NO_DEVICES=1 WLR_RENDER_DRM_DEVICE=$gpu WAYLAND_DISPLAY= \
  SWAYSOCK=$XDG_RUNTIME_DIR/glidecast-bench-strip-sway.sock \
  nohup timeout 600 "$dir/sway/bin/sway" -c "$dir/sway.config" > sway.log 2>&1 < /dev/null &
sw=$(appeared)
rm -f niri.log
WAYLAND_DISPLAY=$sw NIRI_SOCKET= nohup timeout 590 "$dir/niri/bin/niri" -c "$dir/niri.kdl" \
  > niri.log 2>&1 < /dev/null &
for _ in $(seq 1 40); do
  nd=$(grep -oE 'listening on Wayland socket: wayland-[0-9]+' niri.log | grep -oE 'wayland-[0-9]+$' || true)
  [ -n "$nd" ] && break
  sleep 0.5
done
sleep 3
export WAYLAND_DISPLAY=$nd NIRI_SOCKET=$(ls "$XDG_RUNTIME_DIR"/niri."$nd".*.sock | head -1)
# The middle column focused, room to swipe both ways.
"$dir/niri/bin/niri" msg action focus-column 3 >/dev/null
# niri's Mod comes only from a real keyboard (a Wayland virtual keyboard's keys go straight
# to the focused window, and never change the modifiers its bindings see): Super held down
# for the whole run on the outer sway (a second server there, and the probe pressing it),
# whose keyboard the nested niri's window takes as a real one. (On a real output the server
# presses it on its uinput keyboard.)
"$dir/server/bin/glidecast-server" allow "$("$dir/server/bin/glidecast-probe" --fingerprint-self)" probe >/dev/null
WAYLAND_DISPLAY=$sw nohup timeout 580 "$dir/server/bin/glidecast-server" --listen 127.0.0.1:7429 \
  > outer.log 2>&1 < /dev/null &
sleep 2
GLIDECAST_PROBE_KEYSEQ=ffeb+ GLIDECAST_FINGERPRINT=$("$dir/server/bin/glidecast-server" fingerprint) \
  nohup timeout 570 "$dir/server/bin/glidecast-probe" 127.0.0.1:7429 560 > hold.out 2> hold.log < /dev/null &
"$dir/server/bin/glidecast-server" allow "$ME" test >/dev/null
listen=$ADDR:$PORT
[ -n "$DELAY" ] && listen=127.0.0.1:$PORT
GLIDECAST_VERBOSE=1 nohup timeout 580 "$dir/server/bin/glidecast-server" --listen "$listen" \
  > server.log 2>&1 < /dev/null &
if [ -n "$DELAY" ]; then
  nohup timeout 580 "$dir/python3/bin/python3" ~/.cache/glidecast-bench-src/scripts/udp-delay.py \
    "$ADDR:$RELAY" "127.0.0.1:$PORT" "$DELAY" "$LOSS" > relay.log 2>&1 < /dev/null &
fi
sleep 2
"$dir/server/bin/glidecast-server" fingerprint
R
)
to=$ADDR:$PORT
[ -n "${DELAY:-}" ] && to=$ADDR:$RELAY
if [ "${STRIP:-}" = 0 ]; then
  GLIDECAST_STRIP=0 GLIDECAST_BENCH_KEYS=f0000003 GLIDECAST_BENCH_GAP_MS=700 \
    "$CLIENT" --video "$to" --fingerprint "$FP" --bench "$N" 2>&1 | grep -E '^bench' || true
else
  GLIDECAST_VERBOSE=1 GLIDECAST_BENCH_KEYS=f0000004 "$CLIENT" --video "$to" --fingerprint "$FP" --bench "$N" 2>&1 |
    grep -E '^bench strip' || true
fi
remote <<'R'
grep -cE 'input: StripDrag' ~/.cache/glidecast-bench-strip/server.log | sed 's/^/server: strip drag messages: /'
grep -E 'panic|error' ~/.cache/glidecast-bench-strip/server.log | tail -3 || true
R
