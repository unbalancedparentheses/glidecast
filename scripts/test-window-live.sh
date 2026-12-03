#!/usr/bin/env bash
# Single windows against the live niri session, read-only: a view-only test server on
# Tailscale port 7421 (never the 7420 service) on the real session, and glidecast-probe on
# this machine (no window opened, nothing written) streaming WINDOWS on their own with no
# main picture (a 0 × 0 viewport), counting each stream's frames and sizes for SECS. Then
# checks that the server stopped every window cast it started (niri msg casts). niri casts a
# window wherever it is: pick ones on screen, scrolled off it, on other workspaces.
# With CLIENT=1, the real client too (`glidecast --window ID …`, GLIDECAST_DRY=1: no input,
# no niri actions; GLIDECAST_TEST_SECS: its windows drawn in the background, never shown or
# focused), saying how many pictures each of its windows drew.
#
#   WINDOWS=19,41 scripts/test-window-live.sh           niri window ids (niri msg windows)
#   WINDOWS=19 CLOSE=3 SECS=6 scripts/test-window-live.sh   closed by the client after 3 s
#   BIN=~/.cache/x/target/release ...                   a server already built there
set -euo pipefail
DESKTOP=${DESKTOP:-desktop}
WINDOWS=${WINDOWS:?niri window ids, comma-separated}
SECS=${SECS:-5}
PORT=7421
PROBE=${PROBE:-target/release/glidecast-probe}
CLIENT_BIN=${CLIENT_BIN:-target/release/glidecast}
ADDR=${ADDR:-$(ssh "$DESKTOP" tailscale ip -4)}
ME=$("$PROBE" --fingerprint-self)
logs=$(mktemp -d)
if [ -z "${BIN:-}" ]; then
  rsync -a --delete --exclude target --exclude result --exclude .git \
    "$(git rev-parse --show-toplevel)/" "$DESKTOP:.cache/glidecast-test-window-src/"
fi
remote() { ssh "$DESKTOP" ADDR="$ADDR" PORT=$PORT ME="$ME" BIN="${BIN:-}" bash -s; }
stop() {
  remote <<'R' || true
pkill -f '[g]lidecast-test-window-live/' || true
pkill -f "[g]lidecast-server --listen $ADDR:$PORT" || true
R
}
trap stop EXIT
FP=$(remote <<'R'
set -e
dir=~/.cache/glidecast-test-window-live; mkdir -p "$dir"; cd "$dir"
if [ -z "$BIN" ]; then
  nix build -o server "path:$HOME/.cache/glidecast-test-window-src#server" >&2
  BIN=$dir/server/bin
fi
BIN=${BIN/#\~/$HOME}
# The live session's compositor and bus; our own identity and clients.
export XDG_RUNTIME_DIR=/run/user/$(id -u) XDG_CONFIG_HOME=$dir
export DBUS_SESSION_BUS_ADDRESS=unix:path=$XDG_RUNTIME_DIR/bus
export WAYLAND_DISPLAY=$(systemctl --user show-environment | sed -n 's/^WAYLAND_DISPLAY=//p')
"$BIN/glidecast-server" allow "$ME" test-window-live >/dev/null
GLIDECAST_CLIPBOARD=0 GLIDECAST_NOTIFY=0 nohup timeout 120 "$BIN/glidecast-server" \
  --listen "$ADDR:$PORT" --view-only > server.log 2>&1 < /dev/null &
sleep 1
"$BIN/glidecast-server" fingerprint
R
)
GLIDECAST_FINGERPRINT=$FP GLIDECAST_PROBE_NOMAIN=1 GLIDECAST_PROBE_WINDOWS=$WINDOWS \
  GLIDECAST_PROBE_WINDOW_CLOSE=${CLOSE:-} \
  "$PROBE" "$ADDR:$PORT" "$SECS" 2> "$logs/probe.log" | grep -E '^probe window|^window|^frames' || {
  echo "probe failed:"; tail -5 "$logs/probe.log"; }
if [ -n "${CLIENT:-}" ]; then
  args=()
  IFS=, read -ra ids <<< "$WINDOWS"
  for id in "${ids[@]}"; do args+=(--window "$id"); done
  GLIDECAST_DRY=1 GLIDECAST_TEST_SECS=$SECS GLIDECAST_CLIPBOARD=0 GLIDECAST_NOTIFY=0 \
    "$CLIENT_BIN" --video "$ADDR:$PORT" --fingerprint "$FP" "${args[@]}" 2> "$logs/client.log" |
    grep -E '^view' || { echo "client failed:"; tail -5 "$logs/client.log"; }
fi
sleep 1
remote <<'R'
cd ~/.cache/glidecast-test-window-live
grep -E 'window|main picture' server.log | sed 's/^/server: /'
pid=$(pgrep -f "[g]lidecast-server --listen $ADDR:$PORT" || true)
pkill -f "[g]lidecast-server --listen $ADDR:$PORT" || true
sleep 1
export NIRI_SOCKET=$(ls /run/user/$(id -u)/niri.*.sock | head -1)
if niri msg casts | grep -A3 -E '^Cast' | grep -q 'Kind: PipeWire'; then
  echo "casts left:"; niri msg casts
else
  echo "ok: no window cast left"
fi
R
