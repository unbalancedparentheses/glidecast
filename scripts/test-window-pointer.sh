#!/usr/bin/env bash
# The pointer onto a single window's picture (feature::WINDOW_POINTER) against a throwaway
# niri nested in a throwaway headless sway on the desktop (nothing reaches the live session).
# A nested niri can't cast windows, so the server runs with GLIDECAST_TEST_CURSOR=niri: the
# window stream's cursor samples are made up from where niri says a floating window is and
# where the server put the pointer (what the cast's metadata says on the real session);
# everything else is real: the probe's WindowPointer and clicks, the server finding the
# window (place.rs: guesses from niri's IPC, putting the pointer, reading back), niri
# focusing a window that isn't on screen, the presses. The window is wev, floating, which
# prints where each press lands in it; it starts on workspace 1 with workspace 2 shown, so
# the first click must bring it on screen first. Animations are off: niri's IPC says where a
# window ends up, not where it is while it slides (the real cursor metadata says that, and
# place.rs waits for it to stop; unit-tested).
#
#   scripts/test-window-pointer.sh ["x,y;x,y;…"]   points of the window to click
set -euo pipefail
CLICKS=${1:-40,30;300,200;5,5;600,400}
DESKTOP=${DESKTOP:-desktop}
rsync -a --delete --exclude target --exclude result --exclude .git \
  "$(git rev-parse --show-toplevel)/" "$DESKTOP:.cache/glidecast-bench-src/"
ssh "$DESKTOP" "env CLICKS='$CLICKS' bash -s" <<'REMOTE'
set -e
dir=~/.cache/glidecast-test-window-pointer; mkdir -p "$dir"; cd "$dir"
stop() {
  pkill -f '[g]lidecast-test-window-pointer/server/bin/glidecast' || true
  pkill -f '[g]lidecast-test-window-pointer/wev' || true
  pkill -f '[g]lidecast-test-window-pointer/niri.kdl' || true
  pkill -f '[g]lidecast-test-window-pointer/sway.config' || true
}
trap stop EXIT
FLAKE=path:$HOME/.cache/glidecast-bench-src
export XDG_RUNTIME_DIR=/run/user/$(id -u) XDG_CONFIG_HOME=$dir
nix build -o server "$FLAKE#server" 2>/dev/null
for p in sway niri wev; do nix build -o $p nixpkgs#$p 2>/dev/null; done
cat > sway.config <<C
output HEADLESS-1 resolution 1920x1080@60Hz bg #202830 solid_color
default_border none
C
cat > niri.kdl <<C
hotkey-overlay { skip-at-startup; }
prefer-no-csd
layout { gaps 12; struts { top 48; }; }
animations { off; }
window-rule { match app-id="wev"; open-floating true; default-floating-position x=333 y=222 relative-to="top-left"; }
C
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
  SWAYSOCK=$XDG_RUNTIME_DIR/glidecast-test-window-pointer-sway.sock \
  nohup timeout 120 "$dir/sway/bin/sway" -c "$dir/sway.config" > sway.log 2>&1 < /dev/null &
sw=$(appeared)
rm -f niri.log
WAYLAND_DISPLAY=$sw NIRI_SOCKET= nohup timeout 110 "$dir/niri/bin/niri" -c "$dir/niri.kdl" \
  > niri.log 2>&1 < /dev/null &
for _ in $(seq 1 40); do
  nd=$(grep -oE 'listening on Wayland socket: wayland-[0-9]+' niri.log | grep -oE 'wayland-[0-9]+$' || true)
  [ -n "$nd" ] && break
  sleep 0.5
done
export NIRI_SOCKET=$(ls "$XDG_RUNTIME_DIR"/niri."$nd".*.sock | head -1)
niri() { "$dir/niri/bin/niri" msg "$@"; }
WAYLAND_DISPLAY=$nd nohup timeout 100 stdbuf -oL "$dir/wev/bin/wev" > wev.log 2>&1 < /dev/null &
for _ in $(seq 1 40); do
  id=$(niri -j windows | grep -oE '"id":[0-9]+,"title":"[^"]*","app_id":"wev"' | grep -oE '^"id":[0-9]+' | cut -d: -f2 || true)
  [ -n "$id" ] && break
  sleep 0.25
done
[ -n "$id" ] || { echo "no wev window"; exit 1; }
sleep 0.5
niri action focus-workspace 2
sleep 0.5
echo "wev is niri window $id, on workspace 1; shown: workspace $(niri -j workspaces | grep -oE '"idx":[0-9]+,[^}]*"is_active":true' | head -1 | grep -oE '^"idx":[0-9]+' | cut -d: -f2)"
probe() { "$dir/server/bin/glidecast-probe" "$@"; }
"$dir/server/bin/glidecast-server" allow "$(probe --fingerprint-self)" probe >/dev/null
fp=$("$dir/server/bin/glidecast-server" fingerprint)
WAYLAND_DISPLAY=$nd GLIDECAST_TEST_CURSOR=niri GLIDECAST_VERBOSE=1 GLIDECAST_CLIPBOARD=0 \
  GLIDECAST_NOTIFY=0 nohup timeout 60 "$dir/server/bin/glidecast-server" \
  --listen 127.0.0.1:7432 > server.log 2>&1 < /dev/null &
sleep 2
n=$(echo "$CLICKS" | tr ';' '\n' | wc -l)
GLIDECAST_PROBE_WINDOWS=$id GLIDECAST_PROBE_WINDOW_CLICKS=$CLICKS GLIDECAST_FINGERPRINT=$fp \
  timeout 40 "$dir/server/bin/glidecast-probe" 127.0.0.1:7432 $((n + 4)) > probe.out 2> probe.log || true
grep -E '^probe window' probe.out || { echo "probe:"; tail -5 probe.log; }
echo "shown now: workspace $(niri -j workspaces | grep -oE '"idx":[0-9]+,[^}]*"is_active":true' | head -1 | grep -oE '^"idx":[0-9]+' | cut -d: -f2)"
grep -E 'window .* (found|not found)' server.log | sed 's/^/server: /' || true
# Where each press landed in wev (the pointer's last position in its surface before it).
awk -v want="$CLICKS" '
  BEGIN { n = split(want, w, ";"); bad = 0 }
  /wl_pointer\] (enter|motion):/ { if (match($0, /x, y: [-0-9.]+, [-0-9.]+/)) { s = substr($0, RSTART + 6, RLENGTH - 6); split(s, a, ", "); x = a[1] + 0; y = a[2] + 0 } }
  /wl_pointer\] button:.*pressed/ { k++; split(w[k], e, ","); ok = (x == e[1] + 0 && y == e[2] + 0)
    if (!ok) bad++
    printf "press %d at %g,%g in the window: %s\n", k, x, y, (ok ? "ok" : "WANTED " w[k]) }
  END { if (k != n) { printf "%d presses for %d clicks\n", k, n; bad++ }; exit bad > 0 }
' wev.log && echo "all presses where they were meant to be" || { echo "FAILED"; exit 1; }
REMOTE
