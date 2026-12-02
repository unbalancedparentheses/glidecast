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
#   LOCAL=1 scripts/bench.sh              the server from this working tree (copied over)
#   ONLY=video scripts/bench.sh           one backend (vnc or video)
#   DUMP=1 ONLY=video scripts/bench.sh    after the keys, what the client's desktop texture
#                                         holds against a screenshot of the test desktop:
#                                         how many 64x64 tiles are pixel-exact (lossless tiles)
#
# Environment: DESKTOP (ssh name, default desktop), ADDR (the desktop's address as the client
# reaches it, default: what `tailscale ip -4` says there), FLAKE (where the desktop gets
# glidecast-server, default this repository on GitHub), SERVER_ARGS (more arguments for it),
# CLIENT (the glidecast binary, default target/release/glidecast). The test server has its
# own identity (in the bench directory), which lets this client in and is pinned by it.
set -euo pipefail

N=${1:-40}
DESKTOP=${DESKTOP:-desktop}
FLAKE=${FLAKE:-github:unbalancedparentheses/glidecast}
CLIENT=${CLIENT:-target/release/glidecast}
ADDR=${ADDR:-$(ssh "$DESKTOP" tailscale ip -4)}
ME=$("$CLIENT" --fingerprint-self)
if [ -n "${LOCAL:-}" ]; then
  rsync -a --delete --exclude target --exclude result --exclude .git \
    "$(git rev-parse --show-toplevel)/" "$DESKTOP:.cache/glidecast-bench-src/"
  FLAKE=path:.cache/glidecast-bench-src
fi
PORT=7421 VNC=5911 TUNNEL=5912
export GLIDECAST_BENCH_KEYS=${KEYS:-78,ff08}

stop() {
  kill "${tunnel:-}" 2>/dev/null || true
  ssh "$DESKTOP" bash -s <<'REMOTE'
pkill -f '[g]lidecast-bench/server/bin/glidecast-server' || true
pkill -f '[g]lidecast-bench-wayvncctl' || true
pkill -f '[g]lidecast-bench/sway.config' || true
REMOTE
}
trap stop EXIT

FP=$(ssh "$DESKTOP" ADDR="$ADDR" PORT=$PORT VNC=$VNC FILL="${FILL:-}" FLAKE="$FLAKE" ME="$ME" \
  SERVER_ARGS="'${SERVER_ARGS:-}'" bash -s <<'REMOTE'
set -e
case $FLAKE in path:/*) ;; path:*) FLAKE=path:$HOME/${FLAKE#path:} ;; esac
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
echo "$WAYLAND_DISPLAY" > display
nohup timeout 290 nix shell nixpkgs#wayvnc -c wayvnc -C /dev/null \
  -S "$XDG_RUNTIME_DIR/glidecast-bench-wayvncctl" 127.0.0.1 "$VNC" > wayvnc.log 2>&1 < /dev/null &
nix build -o server "$FLAKE#server" >&2
# Its own identity and clients ($XDG_CONFIG_HOME/glidecast, in this directory).
"$dir/server/bin/glidecast-server" allow "$ME" bench >/dev/null
# shellcheck disable=SC2086
nohup timeout 290 "$dir/server/bin/glidecast-server" --listen "$ADDR:$PORT" $SERVER_ARGS \
  > server.log 2>&1 < /dev/null &
sleep 3
if [ -n "$FILL" ]; then
  text=$(for i in $(seq 1 70); do
    printf '%03d the quick brown fox jumps over the lazy dog; pack my box with five dozen liquor jugs\n' "$i"
  done)
  # glidecast-probe comes with the server package
  "$dir/server/bin/glidecast-server" allow "$("$dir/server/bin/glidecast-probe" --fingerprint-self)" bench-fill >/dev/null
  GLIDECAST_PROBE_TYPE="$text" timeout 60 "$dir/server/bin/glidecast-probe" "$ADDR:$PORT" 25 >/dev/null 2>&1 || true
fi
"$dir/server/bin/glidecast-server" fingerprint
REMOTE
)


ssh -f -N -o ExitOnForwardFailure=yes -L $TUNNEL:localhost:$VNC "$DESKTOP"
tunnel=$(pgrep -f "L $TUNNEL:localhost:$VNC" | head -1)
if [ "${ONLY:-vnc}" = vnc ]; then
  "$CLIENT" --port $TUNNEL --bench "$N" 2>&1 | grep '^bench' || echo "vnc: no result"
fi
if [ -n "${DUMP:-}" ]; then
  export GLIDECAST_DUMP=$(mktemp -t glidecast-dump).ppm
fi
if [ "${ONLY:-video}" = video ]; then
  "$CLIENT" --video "$ADDR:$PORT" --fingerprint "$FP" --bench "$N" 2>&1 \
    | grep -E "${GREP:-^bench|glidecast:}" || echo "video: no result"
fi
if [ -n "${DUMP:-}" ] && [ -f "$GLIDECAST_DUMP" ]; then
  shot=$(mktemp -t glidecast-shot).ppm
  ssh "$DESKTOP" 'cd ~/.cache/glidecast-bench && XDG_RUNTIME_DIR=/run/user/$(id -u) WAYLAND_DISPLAY=$(cat display) nix shell nixpkgs#grim -c grim -t ppm -' > "$shot"
  python3 - "$GLIDECAST_DUMP" "$shot" <<'PY'
import sys
def ppm(p):
    b = open(p, 'rb').read()
    parts = b.split(maxsplit=4)
    return int(parts[1]), int(parts[2]), parts[4]
w, h, a = ppm(sys.argv[1]); w2, h2, b = ppm(sys.argv[2])
assert (w, h) == (w2, h2), ((w, h), (w2, h2))
same = differ = 0
for ty in range(0, h, 64):
    for tx in range(0, w, 64):
        rows = [(y * w + tx) * 3 for y in range(ty, min(ty + 64, h))]
        n = min(64, w - tx) * 3
        if b''.join(a[r:r + n] for r in rows) == b''.join(b[r:r + n] for r in rows):
            same += 1
        else:
            differ += 1
print(f"client's picture vs screenshot: {same} of {same + differ} tiles pixel-exact")
PY
  rm -f "$GLIDECAST_DUMP" "$shot"
fi
