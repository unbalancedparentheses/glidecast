#!/usr/bin/env bash
# Where the server finds niri's focused window (focus.rs: its focus ring on the captured
# picture), against a throwaway niri nested in a throwaway headless sway on the desktop
# (nothing reaches the live session; focus moved with `niri msg` on the nested niri). Each
# foot has a background colour of its own; the truth is the box of the focused one's colour
# in a screenshot (grim); each foot redraws a clock, so frames keep coming. The server (GLIDECAST_VERBOSE) logs where it found the window; the
# probe only keeps it capturing.
#
# The ring is the user's (modules/niri/niri.kdl in the dotfiles): 3 px, a gradient from the
# accent blue into violet, rounded corners of 10 with clip-to-geometry, a soft shadow, struts,
# terminals at 0.88 alpha with niri's blur behind; RING= gives another active-gradient
# (`RING='from="#ff9e64" to="#e46876"'`: an orange ring, which only the config finds).
# A nested niri's pictures are upside down in its buffers (its output is Flipped180), and the
# server captures them so: the truth is turned the same way.
#
#   scripts/test-focus.sh
#   RING='from="#ff9e64" to="#e46876"' scripts/test-focus.sh
set -euo pipefail
RING=${RING:-'from="#7fc8ff" to="#957fb8"'}
DESKTOP=${DESKTOP:-desktop}
rsync -a --delete --exclude target --exclude result --exclude .git \
  "$(git rev-parse --show-toplevel)/" "$DESKTOP:.cache/glidecast-bench-src/"
ssh "$DESKTOP" RING="'$RING'" bash -s <<'REMOTE'
set -e
dir=~/.cache/glidecast-test-focus; mkdir -p "$dir"; cd "$dir"
stop() {
  pkill -f '[g]lidecast-test-focus/server/bin/glidecast' || true
  pkill -f '[g]lidecast-test-focus/niri.kdl' || true
  pkill -f '[g]lidecast-test-focus/sway.config' || true
}
trap stop EXIT
FLAKE=path:$HOME/.cache/glidecast-bench-src
export XDG_RUNTIME_DIR=/run/user/$(id -u) XDG_CONFIG_HOME=$dir
nix build -o server "$FLAKE#server" 2>/dev/null
for p in sway niri foot grim python3; do nix build -o $p nixpkgs#$p 2>/dev/null; done
nix build -o numpy nixpkgs#python3Packages.numpy 2>/dev/null
cat > sway.config <<C
output HEADLESS-1 resolution 2560x1080@60Hz bg #202830 solid_color
default_border none
C
printf '%s\n' 'while :; do printf "\r%s" "$(date +%N)"; sleep 0.05; done' > clock.sh
# Background colours (foot's colors-dark.background), one per window.
colors=(c03030 30a040 a040c0 c0a020 2090a0)
{
  echo 'hotkey-overlay { skip-at-startup; }'
  echo 'prefer-no-csd'
  echo 'layout {'
  echo '  gaps 12; center-focused-column "on-overflow"; default-column-width { proportion 0.33333; }'
  echo "  focus-ring { width 3; active-color \"#7fc8ff\"; active-gradient $RING angle=45 relative-to=\"workspace-view\"; inactive-color \"#2a2a37\"; }"
  echo '  border { off; }'
  echo '  shadow { on; softness 30; spread 4; offset x=0 y=6; color "#00000080"; }'
  echo '  struts { left 8; right 8; }'
  echo '}'
  echo 'window-rule { geometry-corner-radius 10; clip-to-geometry true; }'
  echo 'window-rule { match app-id="^w"; background-effect { blur true; }; }'
  i=0
  for c in "${colors[@]}"; do
    echo "spawn-at-startup \"$dir/foot/bin/foot\" \"--app-id\" \"w$i\" \"-o\" \"colors-dark.background=$c\" \"-o\" \"colors-dark.alpha=0.88\" \"sh\" \"$dir/clock.sh\""
    i=$((i + 1))
  done
  # The last one floats, somewhere off the strip's columns.
  echo 'window-rule { match app-id="^w4$"; open-floating true; default-floating-position x=300 y=200 relative-to="top-left"; default-column-width { fixed 700; }; default-window-height { fixed 400; }; }'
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
  SWAYSOCK=$XDG_RUNTIME_DIR/glidecast-test-focus-sway.sock \
  nohup timeout 200 "$dir/sway/bin/sway" -c "$dir/sway.config" > sway.log 2>&1 < /dev/null &
sw=$(appeared)
rm -f niri.log
WAYLAND_DISPLAY=$sw NIRI_SOCKET= nohup timeout 190 "$dir/niri/bin/niri" -c "$dir/niri.kdl" \
  > niri.log 2>&1 < /dev/null &
for _ in $(seq 1 40); do
  nd=$(grep -oE 'listening on Wayland socket: wayland-[0-9]+' niri.log | grep -oE 'wayland-[0-9]+$' || true)
  [ -n "$nd" ] && break
  sleep 0.5
done
sleep 4
export NIRI_SOCKET=$(ls "$XDG_RUNTIME_DIR"/niri."$nd".*.sock | head -1)
niri() { "$dir/niri/bin/niri" msg "$@"; }
probe() { "$dir/server/bin/glidecast-probe" "$@"; }
"$dir/server/bin/glidecast-server" allow "$(probe --fingerprint-self)" probe >/dev/null
fp=$("$dir/server/bin/glidecast-server" fingerprint)
WAYLAND_DISPLAY=$nd GLIDECAST_VERBOSE=1 nohup timeout 150 "$dir/server/bin/glidecast-server" \
  --listen 127.0.0.1:7432 > server.log 2>&1 < /dev/null &
sleep 2
GLIDECAST_FINGERPRINT=$fp timeout 140 "$dir/server/bin/glidecast-probe" 127.0.0.1:7432 120 \
  > probe.out 2> probe.log &
sleep 3
# Each step: a focus change, the picture settled, the truth from a screenshot, and the
# server's newest finding after it.
steps=("focus-tiling" "focus-column-first" "focus-column-right" "focus-column-right" "focus-column-right" \
  "focus-column-left" "focus-floating" "focus-tiling" "focus-column-last")
pass=0; n=0
for s in "${steps[@]}"; do
  niri action "$s" >/dev/null
  sleep 1.2
  WAYLAND_DISPLAY=$nd "$dir/grim/bin/grim" -t ppm shot.ppm; cp shot.ppm "shot-$((n + 1)).ppm"
  app=$(niri -j focused-window | "$dir/python3/bin/python3" -c 'import json,sys; print(json.load(sys.stdin)["app_id"])')
  c=${colors[${app#w}]}
  truth=$(PYTHONPATH=$(echo "$dir"/numpy/lib/python3*/site-packages) "$dir/python3/bin/python3" - "$c" <<'PY'
import sys, numpy as np
c = np.frombuffer(bytes.fromhex(sys.argv[1]), np.uint8).astype(np.int16)
d = open("shot.ppm", "rb").read()
# P6 header: magic, width, height, maxval, then RGB rows.
parts = d.split(maxsplit=4)
w, h = int(parts[1]), int(parts[2])
img = np.frombuffer(parts[4], np.uint8)[:w * h * 3].reshape(h, w, 3).astype(np.int16)
# The foot's background at 0.88 alpha: within 12% of 255 of its colour, whatever is behind.
m = (np.abs(img - c) <= 31).all(axis=2)
# Lone pixels elsewhere (text, antialiasing) aside: rows and columns with a run of it.
rows = np.where(m.sum(axis=1) >= 40)[0]
cols = np.where(m.sum(axis=0) >= 40)[0]
if len(rows) == 0 or len(cols) == 0:
    print("none")
else:
    y0, y1 = rows.min(), rows.max()
    # The server sees the nested niri upside down (Flipped180): so does the truth.
    print(f"{cols.min()} {h - 1 - y1} {cols.max() - cols.min() + 1} {y1 - y0 + 1}")
PY
)
  sleep 0.3
  found=$(grep -oE 'focus: window [0-9]+ at [^ ].*' server.log | tail -1 | grep -oE '\[[0-9, ]+\]|None' | tr -d '[],' || true)
  n=$((n + 1))
  ok=no
  if [ "$truth" != none ] && [ -n "$found" ] && [ "$found" != None ]; then
    read -r tx ty tw th <<< "$truth"; read -r fx fy fw fh <<< "$found"
    d=$(( ${tx}-${fx} )); d=${d#-}; e=$(( ${ty}-${fy} )); e=${e#-}
    f=$(( ${tw}-${fw} )); f=${f#-}; g=$(( ${th}-${fh} )); g=${g#-}
    [ $d -le 2 ] && [ $e -le 2 ] && [ $f -le 3 ] && [ $g -le 3 ] && ok=yes
  fi
  [ $ok = yes ] && pass=$((pass + 1))
  echo "$s: $app truth $truth, found $found: $ok"
done
echo "focus: $pass of $n found exactly (within 2 px)"
grep -c 'focus: window' server.log | sed 's/^/server findings logged: /'
REMOTE
