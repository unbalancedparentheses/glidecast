#!/usr/bin/env bash
# Key-to-screen benchmark, VNC against video, run from the client machine (docs/benchmark.md).
#
# On the desktop it starts a throwaway headless sway (no outputs, no input devices, its own
# sockets: nothing appears on the real screen, nothing reaches the real session) with a foot
# terminal running `cat`, then wayvnc and glidecast-server on it. Here, the client types into
# it and times each key to the first new picture on screen, over VNC and then over video.
# Everything it started is stopped at the end (and is bounded by timeouts anyway).
#
#   scripts/bench.sh [N]                  N keys each (default 40): x and BackSpace by turns
#   FILL=1 KEYS=ff0d scripts/bench.sh     fill the terminal with text first; Enter scrolls it
#
# Environment: DESKTOP (ssh name, default desktop), ADDR (the desktop's address as the client
# reaches it, default: what `tailscale ip -4` says there), FLAKE (where the desktop gets
# glidecast-server, default this repository on GitHub), CLIENT (the glidecast binary,
# default target/release/glidecast). The client must be authorized on the desktop's test
# identity: run once, it prints the command if not.
set -euo pipefail

N=${1:-40}
DESKTOP=${DESKTOP:-desktop}
FLAKE=${FLAKE:-github:unbalancedparentheses/glidecast}
CLIENT=${CLIENT:-target/release/glidecast}
ADDR=${ADDR:-$(ssh "$DESKTOP" tailscale ip -4)}
PORT=7421 VNC=5911 TUNNEL=5912
export GLIDECAST_BENCH_KEYS=${KEYS:-78,ff08}

ssh "$DESKTOP" ADDR="$ADDR" PORT=$PORT VNC=$VNC FILL="${FILL:-}" FLAKE="$FLAKE" bash -s <<'REMOTE'
set -e
dir=~/.cache/glidecast-bench; mkdir -p "$dir"; cd "$dir"
cat > sway.config <<'C'
output HEADLESS-1 resolution 1920x1080 bg #202830 solid_color
default_border none
exec foot -o font=monospace:size=14 cat
C
export XDG_RUNTIME_DIR=/run/user/$(id -u) XDG_CONFIG_HOME=$dir
gpu=$(ls /dev/dri/renderD* | head -1)
before=$(ls "$XDG_RUNTIME_DIR" | grep -E '^wayland-[0-9]+$' || true)
WLR_BACKENDS=headless WLR_LIBINPUT_NO_DEVICES=1 WLR_RENDER_DRM_DEVICE=$gpu WAYLAND_DISPLAY= \
  SWAYSOCK=$XDG_RUNTIME_DIR/glidecast-bench-sway.sock nohup timeout 300 \
  nix shell nixpkgs#sway nixpkgs#foot -c sway -c "$dir/sway.config" > sway.log 2>&1 < /dev/null &
sleep 4
export WAYLAND_DISPLAY=$(comm -13 <(echo "$before") <(ls "$XDG_RUNTIME_DIR" | grep -E '^wayland-[0-9]+$') | head -1)
nohup timeout 290 nix shell nixpkgs#wayvnc -c wayvnc -C /dev/null \
  -S "$XDG_RUNTIME_DIR/glidecast-bench-wayvncctl" 127.0.0.1 "$VNC" > wayvnc.log 2>&1 < /dev/null &
nix build -o server "$FLAKE#server" 2>/dev/null
nohup timeout 290 ./server/bin/glidecast-server --listen "$ADDR:$PORT" > server.log 2>&1 < /dev/null &
sleep 3
if [ -n "$FILL" ]; then
  text=$(for i in $(seq 1 70); do
    printf '%03d the quick brown fox jumps over the lazy dog; pack my box with five dozen liquor jugs\n' "$i"
  done)
  # glidecast-probe comes with the server package
  ./server/bin/glidecast-server allow "$(./server/bin/glidecast-probe --fingerprint-self)" bench-fill >/dev/null
  GLIDECAST_PROBE_TYPE="$text" timeout 60 ./server/bin/glidecast-probe "$ADDR:$PORT" 25 >/dev/null 2>&1 || true
fi
REMOTE

stop() {
  kill "${tunnel:-}" 2>/dev/null || true
  ssh "$DESKTOP" bash -s <<'REMOTE'
pkill -f '[g]lidecast-bench/server/bin/glidecast-server' || true
pkill -f '[g]lidecast-bench-wayvncctl' || true
pkill -f '[g]lidecast-bench/sway.config' || true
REMOTE
}
trap stop EXIT

ssh -f -N -o ExitOnForwardFailure=yes -L $TUNNEL:localhost:$VNC "$DESKTOP"
tunnel=$(pgrep -f "L $TUNNEL:localhost:$VNC" | head -1)
"$CLIENT" --port $TUNNEL --bench "$N" 2>&1 | grep '^bench' || echo "vnc: no result"
"$CLIENT" --video "$ADDR:$PORT" --bench "$N" 2>&1 | grep -E '^bench|allow' || echo "video: no result"
