#!/usr/bin/env bash
# Input through the real client (this Mac's glidecast, as --bench: no focus taken, nothing
# shown) into a throwaway headless sway on the desktop (foot running `cat > typed.txt`;
# nothing reaches the live session), over Tailscale, for long enough for state to go wrong:
# keys with pauses, in bursts, and the server restarted under the client (it reconnects) and
# a second client replacing it. Each Enter the client typed must show up as a line of
# typed.txt; keys that went nowhere are the bug ("only the first key works").
#
#   scripts/test-client-input.sh            this working tree (server and client)
#   N=60 GAP=1500 scripts/test-client-input.sh
set -euo pipefail
DESKTOP=${DESKTOP:-desktop}
N=${N:-40}
GAP=${GAP:-1000}
CLIENT=${CLIENT:-target/release/glidecast}
ADDR=${ADDR:-$(ssh "$DESKTOP" tailscale ip -4)}
PORT=7424
ME=$("$CLIENT" --fingerprint-self)
rsync -a --delete --exclude target --exclude result --exclude .git \
  "$(git rev-parse --show-toplevel)/" "$DESKTOP:.cache/glidecast-bench-src/"
remote() { ssh "$DESKTOP" ADDR="$ADDR" PORT=$PORT ME="$ME" bash -s; }
stop() {
  remote <<'R' || true
pkill -f '[g]lidecast-test-client-input/server/bin/glidecast-server' || true
pkill -f '[g]lidecast-test-client-input/sway.config' || true
R
}
trap stop EXIT
FP=$(remote <<'R'
set -e
dir=~/.cache/glidecast-test-client-input; mkdir -p "$dir"; cd "$dir"; rm -f typed.txt
FLAKE=path:$HOME/.cache/glidecast-bench-src
export XDG_RUNTIME_DIR=/run/user/$(id -u) XDG_CONFIG_HOME=$dir
cat > sway.config <<C
output HEADLESS-1 resolution 1920x1080 bg #202830 solid_color
default_border none
exec foot -o font=monospace:size=14 sh -c 'cat > $dir/typed.txt'
C
gpu=$(ls /dev/dri/renderD* | head -1)
nix build -o server "$FLAKE#server" 2>/dev/null
nix build -o sway nixpkgs#sway 2>/dev/null
nix build -o foot nixpkgs#foot 2>/dev/null
before=$(ls "$XDG_RUNTIME_DIR" | grep -E '^wayland-[0-9]+$' || true)
WLR_BACKENDS=headless WLR_LIBINPUT_NO_DEVICES=1 WLR_RENDER_DRM_DEVICE=$gpu WAYLAND_DISPLAY= \
  PATH=$dir/foot/bin:$PATH SWAYSOCK=$XDG_RUNTIME_DIR/glidecast-test-client-input-sway.sock \
  nohup timeout 600 "$dir/sway/bin/sway" -c "$dir/sway.config" > sway.log 2>&1 < /dev/null &
sleep 3
comm -13 <(echo "$before") <(ls "$XDG_RUNTIME_DIR" | grep -E '^wayland-[0-9]+$') | head -1 > display
"$dir/server/bin/glidecast-server" allow "$ME" test >/dev/null
"$dir/server/bin/glidecast-server" fingerprint
R
)
start_server() {
  remote <<'R'
dir=~/.cache/glidecast-test-client-input; cd "$dir"
export XDG_RUNTIME_DIR=/run/user/$(id -u) XDG_CONFIG_HOME=$dir WAYLAND_DISPLAY=$(cat display)
pkill -f '[g]lidecast-test-client-input/server/bin/glidecast-server' || true
while pgrep -f '[g]lidecast-test-client-input/server/bin/glidecast-server' > /dev/null; do sleep 0.2; done
nohup timeout 590 "$dir/server/bin/glidecast-server" --listen "$ADDR:$PORT" >> server.log 2>&1 < /dev/null &
sleep 1
R
}
start_server
run() { # keys, label
  GLIDECAST_BENCH_KEYS=78,ff0d GLIDECAST_BENCH_GAP_MS=$GAP \
    "$CLIENT" --video "$ADDR:$PORT" --fingerprint "$FP" --bench "$1" 2>&1 \
    | grep -E '^bench video: key|connected again|reconnect' | sed "s/^/$2: /" || true
}
# 1. Keys with pauses, then a server restart under the client, then more keys.
( sleep $(( N * GAP / 2000 )); start_server ) &
run "$N" "restart"
wait
# 2. Two clients: the second replaces the first, which keeps typing into nothing; then the
#    second types.
run 10 "first" &
sleep 3
run 10 "second"
wait
lines=$(remote <<'R'
grep -c '^x$' ~/.cache/glidecast-test-client-input/typed.txt || true
R
)
want=$(( (N + 10) / 2 ))
echo "typed.txt: $lines lines of x (the client sent $(( (N + 20) / 2 )) Enters, about $want of them while connected)"
remote <<'R'
grep -E 'input|letting go|slow' ~/.cache/glidecast-test-client-input/server.log || true
R
